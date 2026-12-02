//! Conservative intra-block TCIM-MIR optimization pass.
//!
//! Runs after `lower::lower_program` and before `codegen::emit_tasm` without changing
//! trap behavior, `AsmBlock` barriers, or aliasing semantics.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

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
    fn ty(self) -> Type {
        match self {
            Self::Int(_, ty) => ty,
            Self::Bool(_) => Type::Bool,
            Self::Trit(_) => Type::Trit,
        }
    }

    fn to_stmt(self, dst: Place) -> MirStmt {
        match self {
            Self::Int(value, _) => MirStmt::ConstInt { dst, value },
            Self::Bool(value) => MirStmt::ConstBool { dst, value },
            Self::Trit(value) => MirStmt::ConstTrit { dst, value },
        }
    }
}

fn visit_term_places(term: &MirTerm, mut visit: impl FnMut(Place)) {
    match term {
        MirTerm::BranchBool { cond, .. } => visit(*cond),
        MirTerm::BranchTrit { scrutinee, .. } => visit(*scrutinee),
        MirTerm::BranchSign { src, .. } => visit(*src),
        MirTerm::BranchCmp { lhs, rhs, .. } => {
            visit(*lhs);
            visit(*rhs);
        }
        MirTerm::Goto(_) | MirTerm::Return => {}
    }
}

pub fn optimize_program(mir: &mut MirProgram) {
    let types = mir.types.clone();
    for func in &mut mir.funcs {
        optimize_func(func, &types);
    }
    inline_small_funcs(mir, &types);
    prune_unreachable_funcs(mir);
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

fn run_cleanup_passes(func: &mut MirFunc, types: &TypeRegistry, max_passes: usize) {
    let ranges = compute_local_ranges(func, types);
    let addr_taken = collect_addr_taken(func, &ranges);
    for _pass in 0..max_passes {
        let mut changed = false;
        let entry_consts = compute_block_entry_consts(func, &addr_taken, &ranges);
        for (idx, bb) in func.blocks.iter_mut().enumerate() {
            if let Some(in_consts) = &entry_consts[idx] {
                changed |= optimize_block(bb, in_consts, &addr_taken, &ranges);
            }
        }
        changed |= simplify_trivial_branches(func);
        changed |= thread_empty_gotos(func);
        compact_unreachable_blocks(func);

        let live_out = compute_live_out(func, &addr_taken, &ranges);
        for (idx, bb) in func.blocks.iter_mut().enumerate() {
            changed |=
                eliminate_dead_writes_with_live_out(bb, &live_out[idx], &addr_taken, &ranges);
            changed |= fuse_compare_branches(bb, &live_out[idx], &addr_taken, &ranges);
            changed |= forward_single_use_temp_copies(bb, &live_out[idx], &addr_taken, &ranges);
        }
        if merge_linear_gotos(func) {
            compact_unreachable_blocks(func);
            changed = true;
        }
        if !changed {
            break;
        }
    }
}

fn optimize_func(func: &mut MirFunc, types: &TypeRegistry) {
    run_cleanup_passes(func, types, 4);
    if hoist_loop_invariant_consts(func, types) {
        run_cleanup_passes(func, types, 4);
    }
    if rotate_while_loops(func) {
        run_cleanup_passes(func, types, 4);
    }
    compact_unused_locals(func, types);
}

fn term_succs(term: &MirTerm) -> Vec<usize> {
    match term {
        MirTerm::Goto(t) => vec![t.0],
        MirTerm::BranchBool {
            true_bb, false_bb, ..
        } => {
            if true_bb == false_bb {
                vec![true_bb.0]
            } else {
                vec![true_bb.0, false_bb.0]
            }
        }
        MirTerm::BranchTrit {
            neg_bb,
            zero_bb,
            pos_bb,
            ..
        }
        | MirTerm::BranchCmp {
            lt_bb: neg_bb,
            eq_bb: zero_bb,
            gt_bb: pos_bb,
            ..
        }
        | MirTerm::BranchSign {
            lt_bb: neg_bb,
            eq_bb: zero_bb,
            gt_bb: pos_bb,
            ..
        } => {
            let mut v = vec![neg_bb.0];
            if !v.contains(&zero_bb.0) {
                v.push(zero_bb.0);
            }
            if !v.contains(&pos_bb.0) {
                v.push(pos_bb.0);
            }
            v
        }
        MirTerm::Return => Vec::new(),
    }
}

fn rewrite_term_targets(term: &mut MirTerm, mut map_bb: impl FnMut(BlockId) -> BlockId) -> bool {
    let mut changed = false;
    let mut update = |target: &mut BlockId| {
        let next = map_bb(*target);
        if next != *target {
            *target = next;
            changed = true;
        }
    };
    match term {
        MirTerm::Goto(t) => update(t),
        MirTerm::BranchBool {
            true_bb, false_bb, ..
        } => {
            update(true_bb);
            update(false_bb);
        }
        MirTerm::BranchTrit {
            neg_bb,
            zero_bb,
            pos_bb,
            ..
        }
        | MirTerm::BranchCmp {
            lt_bb: neg_bb,
            eq_bb: zero_bb,
            gt_bb: pos_bb,
            ..
        }
        | MirTerm::BranchSign {
            lt_bb: neg_bb,
            eq_bb: zero_bb,
            gt_bb: pos_bb,
            ..
        } => {
            update(neg_bb);
            update(zero_bb);
            update(pos_bb);
        }
        MirTerm::Return => {}
    }
    changed
}

fn simplify_trivial_branches(func: &mut MirFunc) -> bool {
    let mut changed = false;
    for bb in &mut func.blocks {
        match bb.term {
            MirTerm::BranchBool {
                true_bb, false_bb, ..
            } if true_bb == false_bb => {
                bb.term = MirTerm::Goto(true_bb);
                changed = true;
            }
            MirTerm::BranchTrit {
                neg_bb,
                zero_bb,
                pos_bb,
                ..
            }
            | MirTerm::BranchCmp {
                lt_bb: neg_bb,
                eq_bb: zero_bb,
                gt_bb: pos_bb,
                ..
            }
            | MirTerm::BranchSign {
                lt_bb: neg_bb,
                eq_bb: zero_bb,
                gt_bb: pos_bb,
                ..
            } if neg_bb == zero_bb && zero_bb == pos_bb => {
                bb.term = MirTerm::Goto(zero_bb);
                changed = true;
            }
            _ => {}
        }
    }
    changed
}

fn thread_empty_gotos(func: &mut MirFunc) -> bool {
    let n = func.blocks.len();
    let mut redirect: Vec<BlockId> = (0..n).map(BlockId).collect();
    for (start, slot) in redirect.iter_mut().enumerate().skip(1) {
        let mut cur = start;
        let mut steps = 0usize;
        while cur != 0
            && steps < n
            && func.blocks[cur]
                .stmts
                .iter()
                .all(|s| matches!(s, MirStmt::SourceLine(_)))
            && matches!(func.blocks[cur].term, MirTerm::Goto(_))
        {
            let MirTerm::Goto(next) = func.blocks[cur].term else {
                unreachable!();
            };
            if next.0 == cur {
                break;
            }
            cur = next.0;
            steps += 1;
        }
        *slot = BlockId(cur);
    }
    let mut changed = false;
    for bb in &mut func.blocks {
        changed |= rewrite_term_targets(&mut bb.term, |b| redirect[b.0]);
    }
    changed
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
        visit_term_places(&bb.term, |p| {
            if let PlaceRoot::Local(id) = p.root {
                if p.offset_trits != 0 || p.ty != func.locals[id.0].ty {
                    out.insert(id);
                }
            }
        });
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

fn update_const_copy_state(
    stmt: &MirStmt,
    consts: &mut HashMap<LocalId, ConstVal>,
    copies: &mut HashMap<LocalId, Place>,
    addr_taken: &HashSet<LocalId>,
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
            {
                if dst.ty == src.ty {
                    copies.insert(dst_id, *src);
                }
            }
        }
        _ => {}
    }
}

fn try_fold_stmt(
    stmt: &MirStmt,
    consts: &HashMap<LocalId, ConstVal>,
    addr_taken: &HashSet<LocalId>,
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
    addr_taken: &HashSet<LocalId>,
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

fn compute_block_entry_consts(
    func: &MirFunc,
    addr_taken: &HashSet<LocalId>,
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
        entry[idx] = Some(in_map.clone());
        let new_out = simulate_block_consts(&func.blocks[idx], &in_map, addr_taken, ranges);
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

fn optimize_block(
    bb: &mut BasicBlock,
    in_consts: &HashMap<LocalId, ConstVal>,
    addr_taken: &HashSet<LocalId>,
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
            MirStmt::IfaceCall { args, .. } => {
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
        if let MirStmt::Copy { dst, src } = stmt {
            if dst == src {
                changed = true;
                continue;
            }
        }

        // Fold known constants & algebraic identities cleanly.
        if let Some(folded) = try_fold_stmt(&stmt, &consts, addr_taken) {
            stmt = folded;
            changed = true;
        }
        if let MirStmt::Copy { dst, src } = stmt {
            if dst == src {
                changed = true;
                continue;
            }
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct LiveRanges {
    intervals: Vec<(i64, i64)>,
}

impl LiveRanges {
    #[cfg(test)]
    fn from_locals(
        locals: impl IntoIterator<Item = LocalId>,
        addr_taken: &HashSet<LocalId>,
        ranges: &[(i64, i64)],
    ) -> Self {
        let mut out = Self::default();
        for id in locals {
            out.add_local(id, addr_taken, ranges);
        }
        out
    }

    fn add_range(&mut self, mut start: i64, mut end: i64) {
        if start >= end {
            return;
        }
        let mut merged = Vec::with_capacity(self.intervals.len() + 1);
        let mut inserted = false;
        for &(s, e) in &self.intervals {
            if e < start {
                merged.push((s, e));
            } else if end < s {
                if !inserted {
                    merged.push((start, end));
                    inserted = true;
                }
                merged.push((s, e));
            } else {
                start = start.min(s);
                end = end.max(e);
            }
        }
        if !inserted {
            merged.push((start, end));
        }
        self.intervals = merged;
    }

    fn remove_range(&mut self, start: i64, end: i64) {
        if start >= end || self.intervals.is_empty() {
            return;
        }
        let mut next = Vec::with_capacity(self.intervals.len() + 1);
        for &(s, e) in &self.intervals {
            if e <= start || s >= end {
                next.push((s, e));
            } else {
                if s < start {
                    next.push((s, start));
                }
                if e > end {
                    next.push((end, e));
                }
            }
        }
        self.intervals = next;
    }

    fn overlaps(&self, start: i64, end: i64) -> bool {
        if start >= end {
            return false;
        }
        self.intervals.iter().any(|&(s, e)| s < end && start < e)
    }

    fn overlaps_local(&self, id: LocalId, ranges: &[(i64, i64)]) -> bool {
        let (start, end) = ranges[id.0];
        self.overlaps(start, end)
    }

    fn add_local(&mut self, id: LocalId, addr_taken: &HashSet<LocalId>, ranges: &[(i64, i64)]) {
        if !addr_taken.contains(&id) {
            let (start, end) = ranges[id.0];
            self.add_range(start, end);
        }
    }

    fn add_all_trackable(&mut self, addr_taken: &HashSet<LocalId>, ranges: &[(i64, i64)]) {
        for (idx, &(start, end)) in ranges.iter().enumerate() {
            if !addr_taken.contains(&LocalId(idx)) {
                self.add_range(start, end);
            }
        }
    }

    fn extend_from(&mut self, other: &Self) {
        for &(s, e) in &other.intervals {
            self.add_range(s, e);
        }
    }
}

fn add_term_reads(
    term: &MirTerm,
    live: &mut LiveRanges,
    addr_taken: &HashSet<LocalId>,
    ranges: &[(i64, i64)],
) {
    visit_term_places(term, |p| match p.root {
        PlaceRoot::Local(id) | PlaceRoot::IndirectLocal(id) => {
            live.add_local(id, addr_taken, ranges);
        }
        _ => {}
    });
}

fn is_brcmp_scalar_ty(ty: Type) -> bool {
    matches!(
        ty,
        Type::Trit | Type::Bool | Type::I3 | Type::I9 | Type::I27
    )
}

fn place_overlaps_local(place: Place, target: LocalId, ranges: &[(i64, i64)]) -> bool {
    match place.root {
        PlaceRoot::Local(id) | PlaceRoot::IndirectLocal(id) => locals_overlap(id, target, ranges),
        _ => false,
    }
}

fn fuse_compare_branches(
    bb: &mut BasicBlock,
    live_out: &LiveRanges,
    addr_taken: &HashSet<LocalId>,
    ranges: &[(i64, i64)],
) -> bool {
    let dst_place = match bb.term {
        MirTerm::BranchBool { cond, .. } => cond,
        MirTerm::BranchTrit { scrutinee, .. } => scrutinee,
        MirTerm::BranchCmp { .. }
        | MirTerm::BranchSign { .. }
        | MirTerm::Goto(_)
        | MirTerm::Return => return false,
    };
    let Some(dst_id) = trackable(dst_place, addr_taken) else {
        return false;
    };
    if live_out.overlaps_local(dst_id, ranges) {
        return false;
    }

    let mut skipped_lifetimes = Vec::new();
    let mut scan = bb.stmts.len();
    let cmp_idx = loop {
        if scan == 0 {
            return false;
        }
        scan -= 1;
        match bb.stmts[scan] {
            MirStmt::SourceLine(_) => continue,
            MirStmt::LifetimeStart(lid) => {
                if locals_overlap(lid, dst_id, ranges) {
                    return false;
                }
                skipped_lifetimes.push(lid);
            }
            _ => break scan,
        }
    };

    let new_term = match (bb.term.clone(), &bb.stmts[cmp_idx]) {
        (
            MirTerm::BranchBool {
                true_bb, false_bb, ..
            },
            MirStmt::Binary { dst, op, lhs, rhs },
        ) if *dst == dst_place
            && lhs.ty == rhs.ty
            && is_brcmp_scalar_ty(lhs.ty)
            && !skipped_lifetimes.iter().any(|&lid| {
                place_overlaps_local(*lhs, lid, ranges) || place_overlaps_local(*rhs, lid, ranges)
            }) =>
        {
            let (lt_bb, eq_bb, gt_bb) = match op {
                BinaryOp::Lt => (true_bb, false_bb, false_bb),
                BinaryOp::Le => (true_bb, true_bb, false_bb),
                BinaryOp::Gt => (false_bb, false_bb, true_bb),
                BinaryOp::Ge => (false_bb, true_bb, true_bb),
                BinaryOp::Eq => (false_bb, true_bb, false_bb),
                BinaryOp::Ne => (true_bb, false_bb, true_bb),
                _ => return false,
            };
            MirTerm::BranchCmp {
                lhs: *lhs,
                rhs: *rhs,
                lt_bb,
                eq_bb,
                gt_bb,
            }
        }
        (
            MirTerm::BranchTrit {
                neg_bb,
                zero_bb,
                pos_bb,
                ..
            },
            MirStmt::Cmp3 { dst, lhs, rhs },
        ) if *dst == dst_place
            && lhs.ty == rhs.ty
            && is_brcmp_scalar_ty(lhs.ty)
            && !skipped_lifetimes.iter().any(|&lid| {
                place_overlaps_local(*lhs, lid, ranges) || place_overlaps_local(*rhs, lid, ranges)
            }) =>
        {
            MirTerm::BranchCmp {
                lhs: *lhs,
                rhs: *rhs,
                lt_bb: neg_bb,
                eq_bb: zero_bb,
                gt_bb: pos_bb,
            }
        }
        _ => return false,
    };

    bb.term = new_term;
    bb.stmts.remove(cmp_idx);
    true
}

fn compute_dominators(func: &MirFunc) -> (Vec<bool>, Vec<Vec<bool>>) {
    let n = func.blocks.len();
    let mut reachable = vec![false; n];
    let mut preds = vec![Vec::new(); n];
    if n == 0 {
        return (reachable, Vec::new());
    }
    let mut queue = VecDeque::new();
    reachable[0] = true;
    queue.push_back(0usize);
    while let Some(idx) = queue.pop_front() {
        for s in term_succs(&func.blocks[idx].term) {
            preds[s].push(idx);
            if !reachable[s] {
                reachable[s] = true;
                queue.push_back(s);
            }
        }
    }

    let mut dom = vec![vec![false; n]; n];
    dom[0][0] = true;
    for (idx, row) in dom.iter_mut().enumerate().skip(1) {
        if reachable[idx] {
            row.fill(true);
        }
    }

    loop {
        let mut changed = false;
        for b in 1..n {
            if !reachable[b] {
                continue;
            }
            let mut new_dom = vec![true; n];
            let mut has_pred = false;
            for &p in &preds[b] {
                if !reachable[p] {
                    continue;
                }
                has_pred = true;
                for (i, slot) in new_dom.iter_mut().enumerate() {
                    *slot &= dom[p][i];
                }
            }
            if !has_pred {
                continue;
            }
            new_dom[b] = true;
            if new_dom != dom[b] {
                dom[b] = new_dom;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    (reachable, dom)
}

fn visit_rewritable_reads_mut(stmt: &mut MirStmt, mut visit: impl FnMut(&mut Place)) {
    match stmt {
        MirStmt::Unary { src, .. }
        | MirStmt::WidenInt { src, .. }
        | MirStmt::NarrowInt { src, .. }
        | MirStmt::IntToFloat { src, .. }
        | MirStmt::FloatToInt { src, .. }
        | MirStmt::FloatCvt { src, .. }
        | MirStmt::BoolToTrit { src, .. }
        | MirStmt::BoundsCheck { index: src, .. }
        | MirStmt::IndexAddr { index: src, .. }
        | MirStmt::DynamicIndexAddr { index: src, .. }
        | MirStmt::PtrOffset { count: src, .. }
        | MirStmt::ListSum { len: src, .. }
        | MirStmt::VecRepeatCopy { elem: src, .. }
        | MirStmt::CopyDynamic { len_trits: src, .. } => visit(src),
        MirStmt::Binary { lhs, rhs, .. }
        | MirStmt::Cmp3 { lhs, rhs, .. }
        | MirStmt::DynamicBoundsCheck {
            index: lhs,
            len: rhs,
        } => {
            visit(lhs);
            visit(rhs);
        }
        MirStmt::Call { args, .. } | MirStmt::IfaceCall { args, .. } => {
            for arg in args {
                if let CallArg::ByValue(p) = arg {
                    visit(p);
                }
            }
        }
        _ => {}
    }
}

fn analyze_const_hoist_candidate(
    bb: &BasicBlock,
    stmt_idx: usize,
    dst: Place,
    dst_id: LocalId,
    live_out_bb: &LiveRanges,
    ranges: &[(i64, i64)],
) -> Option<(Option<usize>, usize)> {
    let mut killed_at = None;
    let mut read_count = 0usize;

    for (k, stmt) in bb.stmts.iter().enumerate().skip(stmt_idx + 1) {
        match stmt {
            MirStmt::AsmBlock { .. } => return None,
            MirStmt::SourceLine(_) => continue,
            MirStmt::LifetimeStart(lid) => {
                if locals_overlap(*lid, dst_id, ranges) {
                    killed_at = Some(k);
                    break;
                }
                continue;
            }
            _ => {}
        }

        let mut total_overlap_reads = 0usize;
        let mut bad_read_or_partial_write = false;
        let mut exact_overwrite = false;
        visit_stmt_places(stmt, |p, is_write| {
            if bad_read_or_partial_write {
                return;
            }
            match p.root {
                PlaceRoot::IndirectLocal(id) => {
                    if locals_overlap(id, dst_id, ranges) {
                        bad_read_or_partial_write = true;
                    }
                }
                PlaceRoot::Local(id) if locals_overlap(id, dst_id, ranges) => {
                    if is_write {
                        if id == dst_id && p == dst {
                            exact_overwrite = true;
                        } else {
                            bad_read_or_partial_write = true;
                        }
                    } else if p == dst {
                        total_overlap_reads += 1;
                    } else {
                        bad_read_or_partial_write = true;
                    }
                }
                _ => {}
            }
        });
        if bad_read_or_partial_write {
            return None;
        }

        // Count how many reads sit in rewritable operand positions without mutating.
        let rewritable_reads = match stmt {
            MirStmt::Unary { src, .. }
            | MirStmt::WidenInt { src, .. }
            | MirStmt::NarrowInt { src, .. }
            | MirStmt::IntToFloat { src, .. }
            | MirStmt::FloatToInt { src, .. }
            | MirStmt::FloatCvt { src, .. }
            | MirStmt::BoolToTrit { src, .. }
            | MirStmt::BoundsCheck { index: src, .. }
            | MirStmt::IndexAddr { index: src, .. }
            | MirStmt::DynamicIndexAddr { index: src, .. }
            | MirStmt::PtrOffset { count: src, .. }
            | MirStmt::ListSum { len: src, .. }
            | MirStmt::VecRepeatCopy { elem: src, .. }
            | MirStmt::CopyDynamic { len_trits: src, .. } => usize::from(*src == dst),
            MirStmt::Binary { lhs, rhs, .. }
            | MirStmt::Cmp3 { lhs, rhs, .. }
            | MirStmt::DynamicBoundsCheck {
                index: lhs,
                len: rhs,
            } => usize::from(*lhs == dst) + usize::from(*rhs == dst),
            MirStmt::Call { args, .. } | MirStmt::IfaceCall { args, .. } => args
                .iter()
                .filter(|arg| matches!(arg, CallArg::ByValue(p) if *p == dst))
                .count(),
            _ => 0,
        };
        if rewritable_reads != total_overlap_reads {
            return None;
        }
        read_count += rewritable_reads;

        if exact_overwrite {
            killed_at = Some(k);
            break;
        }
    }

    if killed_at.is_none() {
        let mut term_bad = false;
        visit_term_places(&bb.term, |p| match p.root {
            PlaceRoot::IndirectLocal(id) if locals_overlap(id, dst_id, ranges) => {
                term_bad = true;
            }
            PlaceRoot::Local(id) if locals_overlap(id, dst_id, ranges) => {
                if p == dst {
                    read_count += 1;
                } else {
                    term_bad = true;
                }
            }
            _ => {}
        });
        if term_bad {
            return None;
        }
        if live_out_bb.overlaps_local(dst_id, ranges) {
            return None;
        }
    }

    (read_count >= 1).then_some((killed_at, read_count))
}

fn rewrite_term_place(term: &mut MirTerm, from: Place, to: Place) {
    match term {
        MirTerm::BranchBool { cond, .. } if *cond == from => *cond = to,
        MirTerm::BranchTrit { scrutinee, .. } if *scrutinee == from => *scrutinee = to,
        MirTerm::BranchSign { src, .. } if *src == from => *src = to,
        MirTerm::BranchCmp { lhs, rhs, .. } => {
            if *lhs == from {
                *lhs = to;
            }
            if *rhs == from {
                *rhs = to;
            }
        }
        _ => {}
    }
}

fn find_natural_loops(func: &MirFunc) -> Vec<(usize, BTreeSet<usize>)> {
    if func.blocks.len() < 2 {
        return Vec::new();
    }
    let (reachable, dom) = compute_dominators(func);
    let n = func.blocks.len();
    let mut preds = vec![Vec::new(); n];
    for (idx, bb) in func.blocks.iter().enumerate() {
        if !reachable[idx] {
            continue;
        }
        for s in term_succs(&bb.term) {
            preds[s].push(idx);
        }
    }

    let mut loops_by_header: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for latch in 0..n {
        if !reachable[latch] {
            continue;
        }
        for header in term_succs(&func.blocks[latch].term) {
            if header == 0 || !dom[latch][header] {
                continue;
            }
            let entry = loops_by_header.entry(header).or_default();
            entry.insert(header);
            if entry.insert(latch) {
                let mut stack = vec![latch];
                while let Some(cur) = stack.pop() {
                    for &p in &preds[cur] {
                        if reachable[p] && entry.insert(p) {
                            stack.push(p);
                        }
                    }
                }
            }
        }
    }

    let mut loops: Vec<(usize, BTreeSet<usize>)> = loops_by_header.into_iter().collect();
    loops.sort_by_key(|(header, blocks)| (std::cmp::Reverse(blocks.len()), *header));
    loops
}

fn hoist_loop_invariant_consts(func: &mut MirFunc, types: &TypeRegistry) -> bool {
    let loops = find_natural_loops(func);
    if loops.is_empty() {
        return false;
    }
    let mut ranges = compute_local_ranges(func, types);
    let addr_taken = collect_addr_taken(func, &ranges);
    let live_out = compute_live_out(func, &addr_taken, &ranges);

    let mut hoisted_any = false;
    let mut const_counter = 0usize;

    for (header, loop_blocks) in loops {
        let mut outside_preds = Vec::new();
        for (p_idx, bb) in func.blocks.iter().enumerate() {
            if !loop_blocks.contains(&p_idx) && term_succs(&bb.term).contains(&header) {
                outside_preds.push(p_idx);
            }
        }
        if outside_preds.is_empty() {
            continue;
        }

        let mut candidates: Vec<(usize, usize, Option<usize>, Place, ConstVal)> = Vec::new();
        for &bb_idx in &loop_blocks {
            let bb = &func.blocks[bb_idx];
            for (stmt_idx, stmt) in bb.stmts.iter().enumerate() {
                let (dst, const_val) = match *stmt {
                    MirStmt::ConstInt { dst, value } if int_width(dst.ty).is_some() => {
                        (dst, ConstVal::Int(value, dst.ty))
                    }
                    MirStmt::ConstBool { dst, value } if dst.ty == Type::Bool => {
                        (dst, ConstVal::Bool(value))
                    }
                    MirStmt::ConstTrit { dst, value } if dst.ty == Type::Trit => {
                        (dst, ConstVal::Trit(value))
                    }
                    _ => continue,
                };
                let Some(dst_id) = trackable(dst, &addr_taken) else {
                    continue;
                };
                if let Some((killed_at, _read_count)) = analyze_const_hoist_candidate(
                    bb,
                    stmt_idx,
                    dst,
                    dst_id,
                    &live_out[bb_idx],
                    &ranges,
                ) {
                    candidates.push((bb_idx, stmt_idx, killed_at, dst, const_val));
                }
            }
        }

        if candidates.is_empty() {
            continue;
        }

        let mut hoisted_places: Vec<(ConstVal, Place)> = Vec::new();
        let mut preheader_stmts = Vec::new();

        for &(_, _, _, _, const_val) in &candidates {
            if hoisted_places.iter().any(|&(c, _)| c == const_val) {
                continue;
            }
            let ty = const_val.ty();
            let width = i64::from(types.width_trits(ty));
            let fp_neg_offset = func.locals_trits + width;
            func.locals_trits = fp_neg_offset;
            let lid = LocalId(func.locals.len());
            func.locals.push(MirLocal {
                id: lid,
                name: format!("__licm_c{const_counter}"),
                ty,
                fp_neg_offset,
            });
            const_counter += 1;
            ranges.push((-fp_neg_offset, -fp_neg_offset + width));
            let place = Place::local(lid, ty);
            preheader_stmts.push(const_val.to_stmt(place));
            hoisted_places.push((const_val, place));
        }

        let pre_bb = BlockId(func.blocks.len());
        func.blocks.push(BasicBlock {
            id: pre_bb,
            stmts: preheader_stmts,
            term: MirTerm::Goto(BlockId(header)),
        });
        for p_idx in outside_preds {
            rewrite_term_targets(&mut func.blocks[p_idx].term, |t| {
                if t.0 == header {
                    pre_bb
                } else {
                    t
                }
            });
        }

        let mut removed_by_bb: BTreeMap<usize, Vec<bool>> = BTreeMap::new();
        for (bb_idx, stmt_idx, killed_at, dst, const_val) in candidates {
            let hoisted_place = hoisted_places
                .iter()
                .find(|&&(c, _)| c == const_val)
                .map(|&(_, p)| p)
                .expect("hoisted constant allocated");

            let bb = &mut func.blocks[bb_idx];
            let end_inclusive = killed_at.unwrap_or_else(|| bb.stmts.len().saturating_sub(1));
            for stmt in &mut bb.stmts[(stmt_idx + 1)..=end_inclusive] {
                visit_rewritable_reads_mut(stmt, |p| {
                    if *p == dst {
                        *p = hoisted_place;
                    }
                });
            }
            if killed_at.is_none() {
                rewrite_term_place(&mut bb.term, dst, hoisted_place);
            }
            let keep = removed_by_bb
                .entry(bb_idx)
                .or_insert_with(|| vec![true; bb.stmts.len()]);
            keep[stmt_idx] = false;
        }

        for (bb_idx, keep) in removed_by_bb {
            let mut iter = keep.into_iter();
            func.blocks[bb_idx].stmts.retain(|_| iter.next().unwrap());
        }
        hoisted_any = true;
    }

    hoisted_any
}

fn rotate_while_loops(func: &mut MirFunc) -> bool {
    let loops = find_natural_loops(func);
    if loops.is_empty() {
        return false;
    }

    let mut rotated_any = false;
    for (header, loop_blocks) in loops {
        if header == 0 {
            continue;
        }
        let succs = term_succs(&func.blocks[header].term);
        if succs.len() < 2 {
            continue;
        }
        let has_in = succs.iter().any(|s| loop_blocks.contains(s));
        let has_out = succs.iter().any(|s| !loop_blocks.contains(s));
        if !has_in || !has_out {
            continue;
        }
        let has_outside_pred = func.blocks.iter().enumerate().any(|(p_idx, bb)| {
            !loop_blocks.contains(&p_idx) && term_succs(&bb.term).contains(&header)
        });
        if !has_outside_pred {
            continue;
        }

        let header_stmts = &func.blocks[header].stmts;
        let has_forbidden = header_stmts.iter().any(|s| {
            matches!(
                s,
                MirStmt::AsmBlock { .. }
                    | MirStmt::Call { .. }
                    | MirStmt::IfaceCall { .. }
                    | MirStmt::SysMemMap { .. }
                    | MirStmt::SysMemUnmap { .. }
            )
        });
        if has_forbidden {
            continue;
        }
        let real_stmts = header_stmts
            .iter()
            .filter(|s| !matches!(s, MirStmt::SourceLine(_) | MirStmt::LifetimeStart(_)))
            .count();
        if real_stmts > 4 {
            continue;
        }

        let latches: Vec<usize> = loop_blocks
            .iter()
            .copied()
            .filter(|&b| {
                b != header && matches!(func.blocks[b].term, MirTerm::Goto(t) if t.0 == header)
            })
            .collect();
        if latches.is_empty() || (real_stmts > 0 && latches.len() > 2) {
            continue;
        }

        let cloned_stmts = func.blocks[header].stmts.clone();
        let cloned_term = func.blocks[header].term.clone();
        for latch in latches {
            func.blocks[latch].stmts.extend(cloned_stmts.clone());
            func.blocks[latch].term = cloned_term.clone();
        }
        rotated_any = true;
    }

    rotated_any
}

fn callee_uses_valid_roots(callee: &MirFunc, types: &TypeRegistry) -> bool {
    let ret_zero = types.width_trits(callee.return_type) == 0;
    let check_place = |p: Place| match p.root {
        PlaceRoot::Local(id) | PlaceRoot::IndirectLocal(id) => id.0 < callee.locals.len(),
        PlaceRoot::Param(i) => i < callee.params.len() && !callee.params[i].is_indirect,
        PlaceRoot::IndirectParam(i) => i < callee.params.len() && callee.params[i].is_indirect,
        PlaceRoot::ReturnSlot => !ret_zero,
        PlaceRoot::SretPtr => false,
        PlaceRoot::Global(_) => true,
    };

    for bb in &callee.blocks {
        for stmt in &bb.stmts {
            if matches!(
                stmt,
                MirStmt::Call { .. } | MirStmt::IfaceCall { .. } | MirStmt::AsmBlock { .. }
            ) {
                return false;
            }
            let mut ok = true;
            visit_stmt_places(stmt, |p, _| {
                if !check_place(p) {
                    ok = false;
                }
            });
            if !ok {
                return false;
            }
        }
        let mut ok = true;
        visit_term_places(&bb.term, |p| {
            if !check_place(p) {
                ok = false;
            }
        });
        if !ok {
            return false;
        }
    }
    true
}

fn is_inlineable_callee(
    callee: &MirFunc,
    caller_id: crate::hir::FuncId,
    main_id: crate::hir::FuncId,
    types: &TypeRegistry,
) -> bool {
    if callee.id == caller_id
        || callee.id == main_id
        || callee.symbol == "__init_globals"
        || callee.has_sret
        || callee.blocks.is_empty()
        || callee.blocks.len() > 12
        || callee.locals_trits > 2048
    {
        return false;
    }
    let real_stmts: usize = callee
        .blocks
        .iter()
        .flat_map(|bb| bb.stmts.iter())
        .filter(|s| !matches!(s, MirStmt::SourceLine(_) | MirStmt::LifetimeStart(_)))
        .count();
    if real_stmts > 48 {
        return false;
    }
    callee_uses_valid_roots(callee, types)
}

fn remap_inlined_place(
    p: Place,
    local_remap: &[LocalId],
    param_locals: &[Option<LocalId>],
    by_addr_args: &[Option<Place>],
    ret_local: Option<LocalId>,
) -> Place {
    match p.root {
        PlaceRoot::Local(id) => Place {
            root: PlaceRoot::Local(local_remap[id.0]),
            offset_trits: p.offset_trits,
            ty: p.ty,
        },
        PlaceRoot::IndirectLocal(id) => Place {
            root: PlaceRoot::IndirectLocal(local_remap[id.0]),
            offset_trits: p.offset_trits,
            ty: p.ty,
        },
        PlaceRoot::Param(i) => {
            let lid = param_locals[i].expect("by-value param remapped");
            Place {
                root: PlaceRoot::Local(lid),
                offset_trits: p.offset_trits,
                ty: p.ty,
            }
        }
        PlaceRoot::IndirectParam(i) => {
            let arg = by_addr_args[i].expect("by-addr param remapped");
            arg.project(p.offset_trits, p.ty)
        }
        PlaceRoot::ReturnSlot => Place {
            root: PlaceRoot::Local(ret_local.expect("return slot remapped")),
            offset_trits: p.offset_trits,
            ty: p.ty,
        },
        PlaceRoot::Global(g) => Place {
            root: PlaceRoot::Global(g),
            offset_trits: p.offset_trits,
            ty: p.ty,
        },
        PlaceRoot::SretPtr => unreachable!("validated non-sret callee"),
    }
}

fn remap_inlined_stmt(
    stmt: &mut MirStmt,
    local_remap: &[LocalId],
    param_locals: &[Option<LocalId>],
    by_addr_args: &[Option<Place>],
    ret_local: Option<LocalId>,
) {
    let rp = |p: &mut Place| {
        *p = remap_inlined_place(*p, local_remap, param_locals, by_addr_args, ret_local);
    };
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
        | MirStmt::VecFillConstBool { dst, .. } => rp(dst),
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
            rp(dst);
            rp(src);
        }
        MirStmt::Cmp3 { dst, lhs, rhs }
        | MirStmt::Binary { dst, lhs, rhs, .. }
        | MirStmt::VecBinary { dst, lhs, rhs, .. }
        | MirStmt::VecDot { dst, lhs, rhs, .. } => {
            rp(dst);
            rp(lhs);
            rp(rhs);
        }
        MirStmt::VecTDot {
            dst,
            int_vec,
            trit_vec,
            ..
        } => {
            rp(dst);
            rp(int_vec);
            rp(trit_vec);
        }
        MirStmt::VecSelect3 {
            dst,
            mask,
            neg,
            zero,
            pos,
            ..
        } => {
            rp(dst);
            rp(mask);
            rp(neg);
            rp(zero);
            rp(pos);
        }
        MirStmt::BoundsCheck { index, .. } => rp(index),
        MirStmt::DynamicBoundsCheck { index, len } => {
            rp(index);
            rp(len);
        }
        MirStmt::IndexAddr {
            dst_ptr,
            base,
            index,
            ..
        } => {
            rp(dst_ptr);
            rp(base);
            rp(index);
        }
        MirStmt::DynamicIndexAddr {
            dst_ptr,
            data_addr,
            index,
            ..
        } => {
            rp(dst_ptr);
            rp(data_addr);
            rp(index);
        }
        MirStmt::PtrOffset {
            dst, ptr, count, ..
        } => {
            rp(dst);
            rp(ptr);
            rp(count);
        }
        MirStmt::ListSum {
            dst,
            data_addr,
            len,
            ..
        } => {
            rp(dst);
            rp(data_addr);
            rp(len);
        }
        MirStmt::CopyDynamic {
            dst_addr,
            src_addr,
            len_trits,
        } => {
            rp(dst_addr);
            rp(src_addr);
            rp(len_trits);
        }
        MirStmt::SysMemMap {
            sys_buf,
            dst_addr,
            dst_status,
            len_trits,
        } => {
            rp(sys_buf);
            rp(dst_addr);
            rp(dst_status);
            rp(len_trits);
        }
        MirStmt::SysMemUnmap {
            sys_buf,
            addr,
            len_trits,
        } => {
            rp(sys_buf);
            rp(addr);
            rp(len_trits);
        }
        MirStmt::LifetimeStart(lid) => {
            *lid = local_remap[lid.0];
        }
        MirStmt::SourceLine(_) => {}
        MirStmt::AsmBlock { .. } | MirStmt::IfaceCall { .. } | MirStmt::Call { .. } => {
            unreachable!("validated leaf callee without calls or asm")
        }
    }
}

fn remap_inlined_term(
    term: &mut MirTerm,
    local_remap: &[LocalId],
    param_locals: &[Option<LocalId>],
    by_addr_args: &[Option<Place>],
    ret_local: Option<LocalId>,
    block_base: usize,
    cont_bb: BlockId,
) {
    let rp = |p: &mut Place| {
        *p = remap_inlined_place(*p, local_remap, param_locals, by_addr_args, ret_local);
    };
    let rb = |bb: &mut BlockId| {
        *bb = BlockId(block_base + bb.0);
    };
    match term {
        MirTerm::Goto(bb) => rb(bb),
        MirTerm::BranchBool {
            cond,
            true_bb,
            false_bb,
        } => {
            rp(cond);
            rb(true_bb);
            rb(false_bb);
        }
        MirTerm::BranchTrit {
            scrutinee,
            neg_bb,
            zero_bb,
            pos_bb,
        } => {
            rp(scrutinee);
            rb(neg_bb);
            rb(zero_bb);
            rb(pos_bb);
        }
        MirTerm::BranchCmp {
            lhs,
            rhs,
            lt_bb,
            eq_bb,
            gt_bb,
        } => {
            rp(lhs);
            rp(rhs);
            rb(lt_bb);
            rb(eq_bb);
            rb(gt_bb);
        }
        MirTerm::BranchSign {
            src,
            lt_bb,
            eq_bb,
            gt_bb,
        } => {
            rp(src);
            rb(lt_bb);
            rb(eq_bb);
            rb(gt_bb);
        }
        MirTerm::Return => *term = MirTerm::Goto(cont_bb),
    }
}

fn call_matches_callee(args: &[CallArg], callee: &MirFunc) -> bool {
    args.len() == callee.params.len()
        && args.iter().zip(&callee.params).all(|(arg, param)| {
            matches!(
                (arg, param.is_indirect),
                (CallArg::ByValue(_), false) | (CallArg::ByAddr(_), true)
            )
        })
}

fn find_inlineable_call(
    caller: &MirFunc,
    snapshot: &[MirFunc],
    caller_id: crate::hir::FuncId,
    main_id: crate::hir::FuncId,
    types: &TypeRegistry,
) -> Option<(usize, usize, crate::hir::FuncId)> {
    if caller.blocks.len() > 128 {
        return None;
    }
    let loops = find_natural_loops(caller);
    if loops.is_empty() {
        return None;
    }
    let mut loop_bbs = BTreeSet::new();
    for (_, blocks) in loops {
        loop_bbs.extend(blocks);
    }
    for (bb_idx, bb) in caller.blocks.iter().enumerate() {
        if !loop_bbs.contains(&bb_idx) {
            continue;
        }
        for (stmt_idx, stmt) in bb.stmts.iter().enumerate() {
            if let MirStmt::Call { func, args, .. } = stmt {
                let callee = &snapshot[func.0];
                if is_inlineable_callee(callee, caller_id, main_id, types)
                    && call_matches_callee(args, callee)
                {
                    return Some((bb_idx, stmt_idx, *func));
                }
            }
        }
    }
    None
}

fn try_inline_call_in_func(
    caller: &mut MirFunc,
    bb_idx: usize,
    call_idx: usize,
    callee: &MirFunc,
    types: &TypeRegistry,
) -> bool {
    let MirStmt::Call { dst, args, .. } = caller.blocks[bb_idx].stmts[call_idx].clone() else {
        return false;
    };
    if !call_matches_callee(&args, callee) {
        return false;
    }

    let caller_base = caller.locals_trits;
    let mut local_remap = Vec::with_capacity(callee.locals.len());
    for cloc in &callee.locals {
        let new_id = LocalId(caller.locals.len());
        local_remap.push(new_id);
        caller.locals.push(MirLocal {
            id: new_id,
            name: format!("__inl_{}_{}", callee.symbol, cloc.name),
            ty: cloc.ty,
            fp_neg_offset: caller_base + cloc.fp_neg_offset,
        });
    }
    caller.locals_trits += callee.locals_trits;

    let mut param_locals = Vec::with_capacity(callee.params.len());
    let mut by_addr_args = Vec::with_capacity(callee.params.len());
    let mut pre_stmts = Vec::new();
    for (idx, (param, arg)) in callee.params.iter().zip(args.iter()).enumerate() {
        match arg {
            CallArg::ByValue(arg_place) => {
                let w = i64::from(types.width_trits(param.ty));
                let lid = LocalId(caller.locals.len());
                caller.locals_trits += w;
                caller.locals.push(MirLocal {
                    id: lid,
                    name: format!("__inl_{}_p{idx}", callee.symbol),
                    ty: param.ty,
                    fp_neg_offset: caller.locals_trits,
                });
                if w > 0 {
                    pre_stmts.push(MirStmt::Copy {
                        dst: Place::local(lid, param.ty),
                        src: *arg_place,
                    });
                }
                param_locals.push(Some(lid));
                by_addr_args.push(None);
            }
            CallArg::ByAddr(arg_place) => {
                param_locals.push(None);
                by_addr_args.push(Some(*arg_place));
            }
        }
    }

    let ret_width = i64::from(types.width_trits(callee.return_type));
    let ret_local = if ret_width > 0 {
        let lid = LocalId(caller.locals.len());
        caller.locals_trits += ret_width;
        caller.locals.push(MirLocal {
            id: lid,
            name: format!("__inl_{}_ret", callee.symbol),
            ty: callee.return_type,
            fp_neg_offset: caller.locals_trits,
        });
        Some(lid)
    } else {
        None
    };

    let tail_stmts = caller.blocks[bb_idx].stmts.split_off(call_idx + 1);
    caller.blocks[bb_idx].stmts.pop(); // remove Call stmt
    caller.blocks[bb_idx].stmts.extend(pre_stmts);

    let callee_entry_bb = BlockId(caller.blocks.len());
    let cont_bb = BlockId(caller.blocks.len() + callee.blocks.len());
    let orig_term = std::mem::replace(
        &mut caller.blocks[bb_idx].term,
        MirTerm::Goto(callee_entry_bb),
    );

    for (offset, cbb) in callee.blocks.iter().enumerate() {
        let mut stmts: Vec<MirStmt> = cbb
            .stmts
            .iter()
            .filter(|s| !matches!(s, MirStmt::SourceLine(_)))
            .cloned()
            .collect();
        for stmt in &mut stmts {
            remap_inlined_stmt(stmt, &local_remap, &param_locals, &by_addr_args, ret_local);
        }
        let mut term = cbb.term.clone();
        remap_inlined_term(
            &mut term,
            &local_remap,
            &param_locals,
            &by_addr_args,
            ret_local,
            callee_entry_bb.0,
            cont_bb,
        );
        caller.blocks.push(BasicBlock {
            id: BlockId(callee_entry_bb.0 + offset),
            stmts,
            term,
        });
    }

    let mut cont_stmts = Vec::with_capacity(tail_stmts.len() + 1);
    if let (Some(dst_place), Some(rlid)) = (dst, ret_local) {
        if ret_width > 0 {
            cont_stmts.push(MirStmt::Copy {
                dst: dst_place,
                src: Place::local(rlid, callee.return_type),
            });
        }
    }
    cont_stmts.extend(tail_stmts);
    caller.blocks.push(BasicBlock {
        id: cont_bb,
        stmts: cont_stmts,
        term: orig_term,
    });
    true
}

fn inline_small_funcs(mir: &mut MirProgram, types: &TypeRegistry) {
    for _round in 0..2 {
        let snapshot = mir.funcs.clone();
        let mut inlined_any = false;
        for caller_idx in 0..mir.funcs.len() {
            let caller_id = mir.funcs[caller_idx].id;
            let mut did_caller = false;
            for _ in 0..16 {
                let Some((bb_idx, call_idx, callee_id)) = find_inlineable_call(
                    &mir.funcs[caller_idx],
                    &snapshot,
                    caller_id,
                    mir.main_id,
                    types,
                ) else {
                    break;
                };
                if try_inline_call_in_func(
                    &mut mir.funcs[caller_idx],
                    bb_idx,
                    call_idx,
                    &snapshot[callee_id.0],
                    types,
                ) {
                    did_caller = true;
                    inlined_any = true;
                } else {
                    break;
                }
            }
            if did_caller {
                optimize_func(&mut mir.funcs[caller_idx], types);
            }
        }
        if !inlined_any {
            break;
        }
    }
}

fn stmt_may_trap_or_call(stmt: &MirStmt) -> bool {
    matches!(
        stmt,
        MirStmt::Call { .. }
            | MirStmt::IfaceCall { .. }
            | MirStmt::CopyDynamic { .. }
            | MirStmt::SysMemMap { .. }
            | MirStmt::SysMemUnmap { .. }
            | MirStmt::BoundsCheck { .. }
            | MirStmt::DynamicBoundsCheck { .. }
            | MirStmt::Binary {
                op: BinaryOp::Div | BinaryOp::Mod,
                ..
            }
    )
}

fn transfer_stmt_liveness(
    stmt: &MirStmt,
    live: &mut LiveRanges,
    addr_taken: &HashSet<LocalId>,
    ranges: &[(i64, i64)],
) {
    if matches!(stmt, MirStmt::AsmBlock { .. }) {
        live.add_all_trackable(addr_taken, ranges);
        return;
    }
    if stmt_may_trap_or_call(stmt) {
        // Trapping/call points preserve prior values only up to the trap, or stay conservative.
        live.add_all_trackable(addr_taken, ranges);
        return;
    }
    // Remove covered trackable writes BEFORE adding reads of this statement (e.g. `x = x + 1`).
    visit_stmt_places(stmt, |p, is_write| {
        if is_write {
            if let Some(wid) = trackable(p, addr_taken) {
                let (w_start, w_end) = ranges[wid.0];
                live.remove_range(w_start, w_end);
            }
        }
    });
    visit_stmt_places(stmt, |p, is_write| {
        let read_id = match p.root {
            PlaceRoot::Local(id) if !is_write => Some(id),
            PlaceRoot::IndirectLocal(id) => Some(id),
            _ => None,
        };
        if let Some(rid) = read_id {
            live.add_local(rid, addr_taken, ranges);
        }
    });
}

fn compute_live_out(
    func: &MirFunc,
    addr_taken: &HashSet<LocalId>,
    ranges: &[(i64, i64)],
) -> Vec<LiveRanges> {
    let n = func.blocks.len();
    let mut live_in: Vec<LiveRanges> = vec![LiveRanges::default(); n];
    let mut live_out: Vec<LiveRanges> = vec![LiveRanges::default(); n];
    let mut preds = vec![Vec::new(); n];
    for (idx, bb) in func.blocks.iter().enumerate() {
        for s in term_succs(&bb.term) {
            preds[s].push(idx);
        }
    }

    let mut queue = VecDeque::new();
    let mut in_queue = vec![false; n];
    for idx in (0..n).rev() {
        queue.push_back(idx);
        in_queue[idx] = true;
    }

    while let Some(idx) = queue.pop_front() {
        in_queue[idx] = false;
        let mut out = LiveRanges::default();
        for s in term_succs(&func.blocks[idx].term) {
            out.extend_from(&live_in[s]);
        }
        let mut in_set = out.clone();
        add_term_reads(&func.blocks[idx].term, &mut in_set, addr_taken, ranges);
        for stmt in func.blocks[idx].stmts.iter().rev() {
            transfer_stmt_liveness(stmt, &mut in_set, addr_taken, ranges);
        }
        live_out[idx] = out;
        if in_set != live_in[idx] {
            live_in[idx] = in_set;
            for &p in &preds[idx] {
                if !in_queue[p] {
                    in_queue[p] = true;
                    queue.push_back(p);
                }
            }
        }
    }
    live_out
}

fn eliminate_dead_writes_with_live_out(
    bb: &mut BasicBlock,
    live_out: &LiveRanges,
    addr_taken: &HashSet<LocalId>,
    ranges: &[(i64, i64)],
) -> bool {
    let mut live = live_out.clone();
    add_term_reads(&bb.term, &mut live, addr_taken, ranges);
    let mut keep = vec![true; bb.stmts.len()];

    for (idx, stmt) in bb.stmts.iter().enumerate().rev() {
        if let Some(dst) = is_pure_removable_write(stmt) {
            if let Some(did) = trackable(dst, addr_taken) {
                if !live.overlaps_local(did, ranges) {
                    keep[idx] = false;
                    continue;
                }
            }
        }
        transfer_stmt_liveness(stmt, &mut live, addr_taken, ranges);
    }

    if keep.iter().any(|&k| !k) {
        let mut iter = keep.into_iter();
        bb.stmts.retain(|_| iter.next().unwrap());
        true
    } else {
        false
    }
}

fn place_may_overlap(a: Place, b: Place, ranges: &[(i64, i64)]) -> bool {
    match (a.root, b.root) {
        (PlaceRoot::IndirectLocal(_), _)
        | (_, PlaceRoot::IndirectLocal(_))
        | (PlaceRoot::IndirectParam(_), _)
        | (_, PlaceRoot::IndirectParam(_))
        | (PlaceRoot::SretPtr, _)
        | (_, PlaceRoot::SretPtr) => true,
        (PlaceRoot::Local(la), PlaceRoot::Local(lb)) => locals_overlap(la, lb, ranges),
        (PlaceRoot::Param(pa), PlaceRoot::Param(pb)) => pa == pb,
        (PlaceRoot::Global(ga), PlaceRoot::Global(gb)) => ga == gb,
        (PlaceRoot::ReturnSlot, PlaceRoot::ReturnSlot) => true,
        _ => false,
    }
}

fn try_retarget_producer(
    stmt: &mut MirStmt,
    expected_dst: Place,
    target: Place,
    ranges: &[(i64, i64)],
) -> bool {
    match stmt {
        MirStmt::ConstInt { dst, .. }
        | MirStmt::ConstBool { dst, .. }
        | MirStmt::ConstTrit { dst, .. }
        | MirStmt::ConstFloat { dst, .. }
            if *dst == expected_dst =>
        {
            *dst = target;
            true
        }
        MirStmt::Binary { dst, op, lhs, rhs } if *dst == expected_dst => {
            let safe = (!place_may_overlap(target, *lhs, ranges)
                && !place_may_overlap(target, *rhs, ranges))
                || (matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul)
                    && lhs.ty == target.ty
                    && rhs.ty == target.ty
                    && (*lhs == target || !place_may_overlap(target, *lhs, ranges))
                    && (*rhs == target || !place_may_overlap(target, *rhs, ranges)));
            if safe {
                *dst = target;
            }
            safe
        }
        MirStmt::Unary { dst, src, .. } if *dst == expected_dst => {
            let safe =
                !place_may_overlap(target, *src, ranges) || (src.ty == target.ty && *src == target);
            if safe {
                *dst = target;
            }
            safe
        }
        MirStmt::WidenInt { dst, src }
        | MirStmt::NarrowInt { dst, src }
        | MirStmt::IntToFloat { dst, src }
        | MirStmt::FloatToInt { dst, src }
        | MirStmt::FloatCvt { dst, src }
        | MirStmt::BoolToTrit { dst, src }
            if *dst == expected_dst =>
        {
            if place_may_overlap(target, *src, ranges) {
                return false;
            }
            *dst = target;
            true
        }
        MirStmt::Cmp3 { dst, lhs, rhs } if *dst == expected_dst => {
            if place_may_overlap(target, *lhs, ranges) || place_may_overlap(target, *rhs, ranges) {
                return false;
            }
            *dst = target;
            true
        }
        _ => false,
    }
}

fn forward_single_use_temp_copies(
    bb: &mut BasicBlock,
    live_out: &LiveRanges,
    addr_taken: &HashSet<LocalId>,
    ranges: &[(i64, i64)],
) -> bool {
    if bb.stmts.len() < 2 {
        return false;
    }
    let mut live = live_out.clone();
    add_term_reads(&bb.term, &mut live, addr_taken, ranges);
    let mut keep = vec![true; bb.stmts.len()];
    let mut changed = false;

    for copy_idx in (0..bb.stmts.len()).rev() {
        if !keep[copy_idx] {
            continue;
        }
        let MirStmt::Copy {
            dst: target,
            src: tmp,
        } = bb.stmts[copy_idx]
        else {
            transfer_stmt_liveness(&bb.stmts[copy_idx], &mut live, addr_taken, ranges);
            continue;
        };

        let can_try = trackable(tmp, addr_taken).filter(|&tid| {
            tmp.ty == target.ty
                && matches!(
                    target.root,
                    PlaceRoot::Local(_)
                        | PlaceRoot::Param(_)
                        | PlaceRoot::ReturnSlot
                        | PlaceRoot::Global(_)
                )
                && !live.overlaps_local(tid, ranges)
        });

        let Some(_tid) = can_try else {
            transfer_stmt_liveness(&bb.stmts[copy_idx], &mut live, addr_taken, ranges);
            continue;
        };

        let mut scan = copy_idx;
        let mut blocked = false;
        while scan > 0 {
            scan -= 1;
            if !keep[scan] {
                continue;
            }
            match bb.stmts[scan] {
                MirStmt::SourceLine(_) => continue,
                MirStmt::LifetimeStart(lid) => {
                    if let PlaceRoot::Local(target_id) = target.root {
                        if locals_overlap(lid, target_id, ranges) {
                            blocked = true;
                            break;
                        }
                    }
                    continue;
                }
                _ => break,
            }
        }

        if !blocked
            && (scan < copy_idx)
            && keep[scan]
            && try_retarget_producer(&mut bb.stmts[scan], tmp, target, ranges)
        {
            keep[copy_idx] = false;
            changed = true;
        } else {
            transfer_stmt_liveness(&bb.stmts[copy_idx], &mut live, addr_taken, ranges);
        }
    }

    if changed {
        let mut iter = keep.into_iter();
        bb.stmts.retain(|_| iter.next().unwrap());
    }
    changed
}

fn compact_unused_locals(func: &mut MirFunc, types: &TypeRegistry) {
    let mut used: HashSet<LocalId> = HashSet::new();
    for bb in &func.blocks {
        for stmt in &bb.stmts {
            visit_stmt_places(stmt, |p, _| {
                if let PlaceRoot::Local(id) | PlaceRoot::IndirectLocal(id) = p.root {
                    used.insert(id);
                }
            });
        }
        visit_term_places(&bb.term, |p| {
            if let PlaceRoot::Local(id) | PlaceRoot::IndirectLocal(id) = p.root {
                used.insert(id);
            }
        });
    }

    for bb in &mut func.blocks {
        bb.stmts
            .retain(|s| !matches!(s, MirStmt::LifetimeStart(lid) if !used.contains(lid)));
    }

    let mut intervals: Vec<(i64, i64, LocalId)> = used
        .iter()
        .filter_map(|&lid| {
            let width = i64::from(types.width_trits(func.locals[lid.0].ty));
            if width <= 0 {
                return None;
            }
            let end = func.locals[lid.0].fp_neg_offset;
            let start = end - width;
            Some((start, end, lid))
        })
        .collect();

    if intervals.is_empty() {
        func.locals_trits = 0;
        return;
    }

    intervals.sort_by_key(|&(start, end, _)| (start, end));
    let mut cur = 0i64;
    let mut idx = 0usize;
    while idx < intervals.len() {
        let cluster_start = intervals[idx].0;
        let mut cluster_end = intervals[idx].1;
        let cluster_begin = idx;
        idx += 1;
        while idx < intervals.len() && intervals[idx].0 < cluster_end {
            cluster_end = cluster_end.max(intervals[idx].1);
            idx += 1;
        }
        let delta = cur - cluster_start;
        for &(_, _, lid) in &intervals[cluster_begin..idx] {
            func.locals[lid.0].fp_neg_offset += delta;
        }
        cur += cluster_end - cluster_start;
    }
    func.locals_trits = cur;
}

fn prune_unreachable_funcs(mir: &mut MirProgram) {
    if mir.funcs.is_empty() {
        return;
    }
    let num_funcs = mir.funcs.len();
    let num_vtables = mir.vtables.len();
    let mut reachable_funcs = vec![false; num_funcs];
    let mut reachable_vtables = vec![false; num_vtables];
    let mut queue = VecDeque::new();

    if mir.main_id.0 < num_funcs {
        reachable_funcs[mir.main_id.0] = true;
        queue.push_back(mir.main_id.0);
    }
    if !mir.globals.is_empty() {
        for (idx, f) in mir.funcs.iter().enumerate() {
            if f.symbol == "__init_globals" && !reachable_funcs[idx] {
                reachable_funcs[idx] = true;
                queue.push_back(idx);
            }
        }
    }

    while let Some(fidx) = queue.pop_front() {
        for bb in &mir.funcs[fidx].blocks {
            for stmt in &bb.stmts {
                match stmt {
                    MirStmt::Call { func, .. } => {
                        if func.0 < num_funcs && !reachable_funcs[func.0] {
                            reachable_funcs[func.0] = true;
                            queue.push_back(func.0);
                        }
                    }
                    MirStmt::VtableAddr { vtable_id, .. } => {
                        if vtable_id.0 < num_vtables && !reachable_vtables[vtable_id.0] {
                            reachable_vtables[vtable_id.0] = true;
                            for &fid in &mir.vtables[vtable_id.0].methods {
                                if fid.0 < num_funcs && !reachable_funcs[fid.0] {
                                    reachable_funcs[fid.0] = true;
                                    queue.push_back(fid.0);
                                }
                            }
                        }
                    }
                    MirStmt::AsmBlock { parts, .. } => {
                        for part in parts {
                            if let MirAsmPart::Raw(text) = part {
                                if text.contains("__fn_") {
                                    for (idx, candidate) in mir.funcs.iter().enumerate() {
                                        if !reachable_funcs[idx]
                                            && text.contains(&format!("__fn_{}", candidate.symbol))
                                        {
                                            reachable_funcs[idx] = true;
                                            queue.push_back(idx);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if reachable_funcs.iter().all(|&r| r) && reachable_vtables.iter().all(|&r| r) {
        return;
    }

    let mut func_remap: Vec<Option<crate::hir::FuncId>> = vec![None; num_funcs];
    let mut new_funcs = Vec::new();
    for (old_idx, mut f) in std::mem::take(&mut mir.funcs).into_iter().enumerate() {
        if reachable_funcs[old_idx] {
            let new_id = crate::hir::FuncId(new_funcs.len());
            func_remap[old_idx] = Some(new_id);
            f.id = new_id;
            new_funcs.push(f);
        }
    }

    let mut vtable_remap: Vec<Option<crate::types::VtableId>> = vec![None; num_vtables];
    let mut new_vtables = Vec::new();
    for (old_idx, mut vt) in std::mem::take(&mut mir.vtables).into_iter().enumerate() {
        if reachable_vtables[old_idx] {
            let new_id = crate::types::VtableId(new_vtables.len());
            vtable_remap[old_idx] = Some(new_id);
            vt.id = new_id;
            for fid in &mut vt.methods {
                *fid = func_remap[fid.0].expect("reachable vtable method remapped");
            }
            new_vtables.push(vt);
        }
    }

    for f in &mut new_funcs {
        for bb in &mut f.blocks {
            for stmt in &mut bb.stmts {
                match stmt {
                    MirStmt::Call { func, .. } => {
                        *func = func_remap[func.0].expect("reachable call target remapped");
                    }
                    MirStmt::VtableAddr { vtable_id, .. } => {
                        *vtable_id =
                            vtable_remap[vtable_id.0].expect("reachable vtable id remapped");
                    }
                    _ => {}
                }
            }
        }
    }

    mir.main_id = func_remap[mir.main_id.0].expect("main_id reachable");
    mir.funcs = new_funcs;
    mir.vtables = new_vtables;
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
        for s in term_succs(&func.blocks[idx].term) {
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
        rewrite_term_targets(&mut bb.term, |t| remap[t.0]);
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
                }
                | MirTerm::BranchCmp {
                    lt_bb: neg_bb,
                    eq_bb: zero_bb,
                    gt_bb: pos_bb,
                    ..
                }
                | MirTerm::BranchSign {
                    lt_bb: neg_bb,
                    eq_bb: zero_bb,
                    gt_bb: pos_bb,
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
        MirStmt::LifetimeStart(_) | MirStmt::SourceLine(_) => {}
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

    #[test]
    fn cross_block_constant_prop_and_cfg_simplification() {
        let src = r#"
            func main() -> i27 {
                x: i27 = 5
                var y: i27 = 0
                if x > 0 {
                    y = x + 2
                } else {
                    y = 99
                }
                if y == 7 {
                    return 42
                } else {
                    return 1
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
        assert_eq!(vm.exit_code(), Some(42));
    }

    #[test]
    fn cross_block_dead_write_and_empty_goto_threading() {
        // Build a synthetic MIR function with an empty goto block, identical branch targets,
        // and a predecessor write whose local is never read in any successor.
        let types = TypeRegistry::new();
        let x_id = LocalId(0);
        let y_id = LocalId(1);
        let dead_id = LocalId(2);
        let cond_id = LocalId(3);
        let mut func = MirFunc {
            id: crate::hir::FuncId(0),
            symbol: "synthetic".to_string(),
            has_sret: false,
            params: Vec::new(),
            return_type: Type::I27,
            io_size: 27,
            locals: vec![
                MirLocal {
                    id: x_id,
                    name: "x".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 27,
                },
                MirLocal {
                    id: y_id,
                    name: "y".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 54,
                },
                MirLocal {
                    id: dead_id,
                    name: "dead".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 81,
                },
                MirLocal {
                    id: cond_id,
                    name: "cond".to_string(),
                    ty: Type::Bool,
                    fp_neg_offset: 82,
                },
            ],
            locals_trits: 82,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![
                        MirStmt::ConstInt {
                            dst: Place::local(dead_id, Type::I27),
                            value: 123,
                        },
                        MirStmt::ConstInt {
                            dst: Place::local(x_id, Type::I27),
                            value: 10,
                        },
                        MirStmt::ConstBool {
                            dst: Place::local(cond_id, Type::Bool),
                            value: true,
                        },
                    ],
                    term: MirTerm::BranchBool {
                        cond: Place::local(cond_id, Type::Bool),
                        true_bb: BlockId(1),
                        false_bb: BlockId(1),
                    },
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: Vec::new(),
                    term: MirTerm::Goto(BlockId(2)),
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![
                        MirStmt::Binary {
                            dst: Place::local(y_id, Type::I27),
                            op: BinaryOp::Add,
                            lhs: Place::local(x_id, Type::I27),
                            rhs: Place::local(x_id, Type::I27),
                        },
                        MirStmt::Copy {
                            dst: Place::return_slot(Type::I27),
                            src: Place::local(y_id, Type::I27),
                        },
                    ],
                    term: MirTerm::Return,
                },
            ],
            source_file: None,
            source_line: 0,
        };
        optimize_func(&mut func, &types);
        assert_eq!(func.blocks.len(), 1);
        assert!(!func.blocks[0].stmts.iter().any(|s| {
            matches!(s, MirStmt::ConstInt { dst, .. } if dst.root == PlaceRoot::Local(dead_id))
        }));
        assert!(func.blocks[0].stmts.iter().any(|s| {
            matches!(s, MirStmt::ConstInt { dst, value: 20 } if dst.root == PlaceRoot::ReturnSlot)
        }));
    }

    #[test]
    fn cross_block_liveness_preserves_reads_and_overlapping_slots() {
        let types = TypeRegistry::new();
        let a_id = LocalId(0);
        let b_id = LocalId(1);
        let cond_id = LocalId(2);
        // `a` and `b` share the exact same physical offset (`27`); reading `b` in successor
        // must keep `a`'s write in predecessor if `b` overlaps `a`.
        let mut func = MirFunc {
            id: crate::hir::FuncId(0),
            symbol: "overlap".to_string(),
            has_sret: false,
            params: Vec::new(),
            return_type: Type::I27,
            io_size: 27,
            locals: vec![
                MirLocal {
                    id: a_id,
                    name: "a".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 27,
                },
                MirLocal {
                    id: b_id,
                    name: "b".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 27,
                },
                MirLocal {
                    id: cond_id,
                    name: "cond".to_string(),
                    ty: Type::Bool,
                    fp_neg_offset: 28,
                },
            ],
            locals_trits: 28,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![MirStmt::ConstInt {
                        dst: Place::local(a_id, Type::I27),
                        value: 7,
                    }],
                    term: MirTerm::BranchBool {
                        cond: Place::local(cond_id, Type::Bool),
                        true_bb: BlockId(1),
                        false_bb: BlockId(2),
                    },
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![MirStmt::Copy {
                        dst: Place::return_slot(Type::I27),
                        src: Place::local(b_id, Type::I27),
                    }],
                    term: MirTerm::Return,
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![MirStmt::ConstInt {
                        dst: Place::return_slot(Type::I27),
                        value: 0,
                    }],
                    term: MirTerm::Return,
                },
            ],
            source_file: None,
            source_line: 0,
        };
        optimize_func(&mut func, &types);
        assert!(func.blocks[0].stmts.iter().any(|s| {
            matches!(s, MirStmt::ConstInt { dst, value: 7 } if dst.root == PlaceRoot::Local(a_id))
        }));
    }

    #[test]
    fn prunes_unreachable_functions_and_vtables_safely() {
        let src = r#"
            use std.algo

            val G_BASE: i27 = 5

            interface Greet {
                func tag(self) -> i27
            }
            struct DeadStruct: Greet {
                pub x: i27
                pub func tag(self) -> i27 { return self.x }
            }
            struct LiveStruct: Greet {
                pub y: i27
                pub func tag(self) -> i27 { return self.y }
            }

            func dead_helper(k: i27) -> i27 {
                val d = DeadStruct { x: k }
                val v: Greet = d as Greet
                return v.tag()
            }

            func live_helper(xs: list<i27>) -> i27 {
                val ls = LiveStruct { y: G_BASE }
                val v: Greet = ls as Greet
                return algo.min_i27(xs).unwrap_or(0) + v.tag()
            }

            func main() -> i27 {
                var xs = list<i27>.new()
                xs.push(11)
                xs.push(3)
                return live_helper(xs)
            }
        "#;
        let mir = compile_to_mir(src).unwrap();
        assert!(mir.funcs.iter().any(|f| f.symbol.contains("live_helper")));
        assert!(!mir.funcs.iter().any(|f| f.symbol.contains("dead_helper")));
        assert!(!mir.funcs.iter().any(|f| f.symbol.contains("sort_f54")));
        assert!(mir.funcs.iter().any(|f| f.symbol == "__init_globals"));
        assert_eq!(mir.vtables.len(), 1);

        let tef = compile_to_tef(src).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(8));
    }

    #[test]
    fn forwards_single_use_temp_copies_and_preserves_width_and_liveness() {
        let types = TypeRegistry::new();
        let x_id = LocalId(0);
        let y_id = LocalId(1);
        let tmp_id = LocalId(2);
        let cond_tmp = LocalId(3);
        let cond_keep = LocalId(4);
        let mut func = MirFunc {
            id: crate::hir::FuncId(0),
            symbol: "fwd".to_string(),
            has_sret: false,
            params: Vec::new(),
            return_type: Type::I27,
            io_size: 27,
            locals: vec![
                MirLocal {
                    id: x_id,
                    name: "x".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 27,
                },
                MirLocal {
                    id: y_id,
                    name: "y".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 54,
                },
                MirLocal {
                    id: tmp_id,
                    name: "tmp".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 81,
                },
                MirLocal {
                    id: cond_tmp,
                    name: "cond_tmp".to_string(),
                    ty: Type::Bool,
                    fp_neg_offset: 82,
                },
                MirLocal {
                    id: cond_keep,
                    name: "cond_keep".to_string(),
                    ty: Type::Bool,
                    fp_neg_offset: 83,
                },
            ],
            locals_trits: 83,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![
                        MirStmt::ConstInt {
                            dst: Place::local(x_id, Type::I27),
                            value: 10,
                        },
                        MirStmt::ConstInt {
                            dst: Place::local(y_id, Type::I27),
                            value: 5,
                        },
                        MirStmt::Binary {
                            dst: Place::local(tmp_id, Type::I27),
                            op: BinaryOp::Add,
                            lhs: Place::local(x_id, Type::I27),
                            rhs: Place::local(y_id, Type::I27),
                        },
                        MirStmt::Copy {
                            dst: Place::local(x_id, Type::I27),
                            src: Place::local(tmp_id, Type::I27),
                        },
                        MirStmt::Binary {
                            dst: Place::local(cond_tmp, Type::Bool),
                            op: BinaryOp::Lt,
                            lhs: Place::local(x_id, Type::I27),
                            rhs: Place::local(y_id, Type::I27),
                        },
                        MirStmt::Copy {
                            dst: Place::local(cond_keep, Type::Bool),
                            src: Place::local(cond_tmp, Type::Bool),
                        },
                    ],
                    term: MirTerm::BranchBool {
                        cond: Place::local(cond_tmp, Type::Bool),
                        true_bb: BlockId(1),
                        false_bb: BlockId(1),
                    },
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![MirStmt::Copy {
                        dst: Place::return_slot(Type::I27),
                        src: Place::local(x_id, Type::I27),
                    }],
                    term: MirTerm::Return,
                },
            ],
            source_file: None,
            source_line: 0,
        };
        let ranges = compute_local_ranges(&func, &types);
        let addr_taken = HashSet::new();
        let live_out = LiveRanges::from_locals([x_id], &addr_taken, &ranges);
        assert!(forward_single_use_temp_copies(
            &mut func.blocks[0],
            &live_out,
            &addr_taken,
            &ranges,
        ));
        // `Binary Add` forwarded straight into `x_id`; `cond_tmp` is STILL live for BranchBool so NOT dropped.
        assert!(func.blocks[0].stmts.iter().any(|s| {
            matches!(
                s,
                MirStmt::Binary {
                    dst,
                    op: BinaryOp::Add,
                    lhs,
                    rhs
                } if dst.root == PlaceRoot::Local(x_id)
                    && lhs.root == PlaceRoot::Local(x_id)
                    && rhs.root == PlaceRoot::Local(y_id)
            )
        }));
        assert!(func.blocks[0].stmts.iter().any(|s| {
            matches!(
                s,
                MirStmt::Copy { dst, src }
                    if dst.root == PlaceRoot::Local(cond_keep)
                        && src.root == PlaceRoot::Local(cond_tmp)
            )
        }));
    }

    #[test]
    fn compacts_unused_locals_while_preserving_overlap_clusters() {
        let types = TypeRegistry::new();
        let a_id = LocalId(0);
        let dead_id = LocalId(1);
        let u1_id = LocalId(2);
        let u2_id = LocalId(3);
        let mut func = MirFunc {
            id: crate::hir::FuncId(0),
            symbol: "compact".to_string(),
            has_sret: false,
            params: Vec::new(),
            return_type: Type::I27,
            io_size: 27,
            locals: vec![
                MirLocal {
                    id: a_id,
                    name: "a".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 27, // [0..27)
                },
                MirLocal {
                    id: dead_id,
                    name: "dead".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 54, // [27..54) -> dead gap
                },
                MirLocal {
                    id: u1_id,
                    name: "u1".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 81, // [54..81)
                },
                MirLocal {
                    id: u2_id,
                    name: "u2".to_string(),
                    ty: Type::Bool,
                    fp_neg_offset: 55, // [54..55) overlaps u1
                },
            ],
            locals_trits: 81,
            blocks: vec![BasicBlock {
                id: BlockId(0),
                stmts: vec![
                    MirStmt::LifetimeStart(dead_id),
                    MirStmt::ConstInt {
                        dst: Place::local(a_id, Type::I27),
                        value: 1,
                    },
                    MirStmt::ConstInt {
                        dst: Place::local(u1_id, Type::I27),
                        value: 2,
                    },
                    MirStmt::ConstBool {
                        dst: Place::local(u2_id, Type::Bool),
                        value: true,
                    },
                    MirStmt::Copy {
                        dst: Place::return_slot(Type::I27),
                        src: Place::local(a_id, Type::I27),
                    },
                ],
                term: MirTerm::Return,
            }],
            source_file: None,
            source_line: 0,
        };
        compact_unused_locals(&mut func, &types);
        assert_eq!(func.locals_trits, 54);
        assert_eq!(func.locals[a_id.0].fp_neg_offset, 27);
        assert_eq!(func.locals[u1_id.0].fp_neg_offset, 54);
        assert_eq!(func.locals[u2_id.0].fp_neg_offset, 28);
        assert!(!func.blocks[0]
            .stmts
            .iter()
            .any(|s| matches!(s, MirStmt::LifetimeStart(_))));
    }

    #[test]
    fn brcmp_fusion_all_int_ops_and_cmp3() {
        let src = r#"
            func cmp_i27(a: i27, b: i27) -> i27 {
                var mask: i27 = 0
                if a < b { mask += 1 }
                if a <= b { mask += 2 }
                if a > b { mask += 4 }
                if a >= b { mask += 8 }
                if a == b { mask += 16 }
                if a != b { mask += 32 }
                match (a cmp b) {
                    0t- -> { mask += 64 }
                    0t0 -> { mask += 128 }
                    0t+ -> { mask += 256 }
                }
                return mask
            }

            func cmp_other(x: i3, y: i3, b1: bool, b2: bool, t1: trit, t2: trit) -> i27 {
                var acc: i27 = 0
                if x < y { acc += 1 }
                if b1 == b2 { acc += 2 }
                if t1 != t2 { acc += 4 }
                return acc
            }

            func main() -> i27 {
                val c1 = cmp_i27(3, 5)
                val c2 = cmp_i27(5, 5)
                val c3 = cmp_i27(7, 5)
                val c4 = cmp_other(-1, 2, true, true, 0t-, 0t+)
                if c1 == 99 && c2 == 154 && c3 == 300 && c4 == 7 {
                    return 0
                }
                return 1
            }
        "#;
        let mir = compile_to_mir(src).unwrap();
        let cmp_fn = mir.funcs.iter().find(|f| f.symbol == "cmp_i27").unwrap();
        let brcmp_count = cmp_fn
            .blocks
            .iter()
            .filter(|bb| matches!(bb.term, MirTerm::BranchCmp { .. }))
            .count();
        assert_eq!(brcmp_count, 7, "cmp_i27 MIR:\n{cmp_fn:#?}");

        let cmp_other = mir.funcs.iter().find(|f| f.symbol == "cmp_other").unwrap();
        assert_eq!(
            cmp_other
                .blocks
                .iter()
                .filter(|bb| matches!(bb.term, MirTerm::BranchCmp { .. }))
                .count(),
            3
        );

        let tasm = crate::compile_to_tasm(src).unwrap();
        assert!(tasm.contains("BRCMP.27"));
        assert!(tasm.contains("BRCMP.3"));
        assert!(tasm.contains("BRCMP.1"));
        assert!(!tasm.contains("    CMP.27"));
        assert!(!tasm.contains("cmp_lt"));

        let tef = compile_to_tef(src).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(0));
    }

    #[test]
    fn brcmp_fusion_skips_float_and_live_cond() {
        let src = r#"
            func check_float(x: f27, y: f27) -> i27 {
                if x < y { return 1 }
                return 0
            }

            func check_live_cond(a: i27, b: i27) -> i27 {
                val c: bool = a < b
                var res: i27 = 0
                if c { res = 10 }
                if c { res += 5 }
                return res
            }

            func main() -> i27 {
                if check_float(1.0, 2.0) == 1 && check_live_cond(1, 2) == 15 {
                    return 0
                }
                return 1
            }
        "#;
        let mir = compile_to_mir(src).unwrap();
        let float_fn = mir
            .funcs
            .iter()
            .find(|f| f.symbol == "check_float")
            .unwrap();
        assert!(!float_fn
            .blocks
            .iter()
            .any(|bb| matches!(bb.term, MirTerm::BranchCmp { .. })));

        let live_fn = mir
            .funcs
            .iter()
            .find(|f| f.symbol == "check_live_cond")
            .unwrap();
        // `c` is live across the first branch, so first branch keeps BranchBool (no BranchCmp)
        // and the Binary Lt remains emitted before it.
        assert!(live_fn.blocks[0].stmts.iter().any(|s| matches!(
            s,
            MirStmt::Binary {
                op: BinaryOp::Lt,
                ..
            }
        )));
        assert!(!matches!(live_fn.blocks[0].term, MirTerm::BranchCmp { .. }));

        let tef = compile_to_tef(src).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(0));
    }

    #[test]
    fn brcmp_constant_folding() {
        let types = TypeRegistry::new();
        let a_id = LocalId(0);
        let b_id = LocalId(1);
        let mut func = MirFunc {
            id: crate::hir::FuncId(0),
            symbol: "fold_brcmp".to_string(),
            has_sret: false,
            params: Vec::new(),
            return_type: Type::I27,
            io_size: 27,
            locals: vec![
                MirLocal {
                    id: a_id,
                    name: "a".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 27,
                },
                MirLocal {
                    id: b_id,
                    name: "b".to_string(),
                    ty: Type::I27,
                    fp_neg_offset: 54,
                },
            ],
            locals_trits: 54,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![
                        MirStmt::ConstInt {
                            dst: Place::local(a_id, Type::I27),
                            value: 3,
                        },
                        MirStmt::ConstInt {
                            dst: Place::local(b_id, Type::I27),
                            value: 7,
                        },
                    ],
                    term: MirTerm::BranchCmp {
                        lhs: Place::local(a_id, Type::I27),
                        rhs: Place::local(b_id, Type::I27),
                        lt_bb: BlockId(1),
                        eq_bb: BlockId(2),
                        gt_bb: BlockId(3),
                    },
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![MirStmt::ConstInt {
                        dst: Place::return_slot(Type::I27),
                        value: 11,
                    }],
                    term: MirTerm::Return,
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![MirStmt::ConstInt {
                        dst: Place::return_slot(Type::I27),
                        value: 22,
                    }],
                    term: MirTerm::Return,
                },
                BasicBlock {
                    id: BlockId(3),
                    stmts: vec![MirStmt::ConstInt {
                        dst: Place::return_slot(Type::I27),
                        value: 33,
                    }],
                    term: MirTerm::Return,
                },
            ],
            source_file: None,
            source_line: 0,
        };
        optimize_func(&mut func, &types);
        assert_eq!(func.blocks.len(), 1);
        assert!(matches!(func.blocks[0].term, MirTerm::Return));
        assert!(func.blocks[0].stmts.iter().any(|s| matches!(
            s,
            MirStmt::ConstInt { dst, value: 11 } if *dst == Place::return_slot(Type::I27)
        )));
    }

    #[test]
    fn licm_hoists_loop_constants_and_preserves_pack_temp_slots() {
        let src = r#"
            func tight_sum(limit: i27) -> i27 {
                var sum: i27 = 0
                var n: i27 = limit
                while n > 1 {
                    sum += n
                    n -= 2
                }
                return sum
            }

            func nested_loops(rows: i27, cols: i27) -> i27 {
                var total: i27 = 0
                var i: i27 = 0
                while i < rows {
                    var j: i27 = 0
                    while j < cols {
                        total += j + 2
                        j += 1
                    }
                    i += 1
                }
                return total
            }

            func main() -> i27 {
                if tight_sum(10) == 30 && nested_loops(3, 4) == 42 {
                    return 0
                }
                return 1
            }
        "#;
        let mir = compile_to_mir(src).unwrap();
        let tight = mir.funcs.iter().find(|f| f.symbol == "tight_sum").unwrap();
        let loop_bb = tight
            .blocks
            .iter()
            .find(|bb| matches!(bb.term, MirTerm::BranchCmp { gt_bb, .. } if gt_bb == bb.id))
            .unwrap_or_else(|| panic!("expected rotated BranchCmp loop in tight_sum:\n{tight:?}"));
        assert!(
            !loop_bb
                .stmts
                .iter()
                .any(|s| matches!(s, MirStmt::ConstInt { .. })),
            "rotated loop block still contains ConstInt in tight_sum:\n{tight:?}"
        );

        let tasm = crate::compile_to_tasm(src).unwrap();
        let start = tasm.find("__fn_tight_sum:").unwrap();
        let end = tasm[start..].find("__fn_nested_loops:").unwrap() + start;
        let tight_asm = &tasm[start..end];
        assert!(tight_asm.contains("BRCMP.27"), "tight_asm:\n{tight_asm}");
        let loop_lbl = format!("__fn_tight_sum_bb{}:", loop_bb.id.0);
        let loop_pos = tight_asm.find(&loop_lbl).unwrap();
        let ret_pos = tight_asm[loop_pos..]
            .find("JMP [FP+0]")
            .map_or(tight_asm.len(), |off| loop_pos + off);
        assert!(
            !tight_asm[loop_pos..ret_pos].contains("FILL.27"),
            "rotated loop still contains FILL.27:\n{tight_asm}"
        );

        let tef = compile_to_tef(src).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(0));
    }

    #[test]
    fn licm_does_not_regress_loop_var_const_assign() {
        let src = r#"
            func main() -> i27 {
                var i: i27 = 0
                var x: i27 = 7
                while i < 4 {
                    if i == 2 {
                        x = 0
                    }
                    x += 1
                    i += 1
                }
                if x == 2 { return 0 }
                return 1
            }
        "#;
        let mir = compile_to_mir(src).unwrap();
        let main = &mir.funcs[mir.main_id.0];
        let has_zero_assign = main.blocks.iter().skip(1).any(|bb| {
            bb.stmts
                .iter()
                .any(|s| matches!(s, MirStmt::ConstInt { value: 0, .. }))
        });
        assert!(has_zero_assign, "x = 0 inside loop should remain ConstInt");

        let tef = compile_to_tef(src).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(0));
    }

    #[test]
    fn brs_zero_compare_specialization() {
        let src = r#"
            func check_signs(a: i27, t: trit) -> i27 {
                var score: i27 = 0
                if a > 0 { score += 1 }
                if 0 < a { score += 2 }
                if a == 0 { score += 4 }
                if t == 0t0 { score += 8 }
                return score
            }

            func main() -> i27 {
                if check_signs(-5, 0t0) == 8 && check_signs(0, 0t0) == 12 && check_signs(5, 0t+) == 3 {
                    return 0
                }
                return 1
            }
        "#;
        let mir = compile_to_mir(src).unwrap();
        let f = mir
            .funcs
            .iter()
            .find(|f| f.symbol == "check_signs")
            .unwrap();
        let brs_count = f
            .blocks
            .iter()
            .filter(|bb| matches!(bb.term, MirTerm::BranchSign { .. }))
            .count();
        assert_eq!(brs_count, 4, "expected 4 BranchSign terms:\n{f:#?}");

        let tasm = crate::compile_to_tasm(src).unwrap();
        assert!(tasm.contains("BRS.27"));
        assert!(tasm.contains("BRS.1"));

        let tef = compile_to_tef(src).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(0));
    }

    #[test]
    fn loop_rotation_turns_while_into_tail_tested_loop() {
        let src = r#"
            func main() -> i27 {
                var sum: i27 = 0
                var n: i27 = 100
                while n > 0 {
                    sum += n
                    n -= 1
                }
                if sum == 5050 { return 0 }
                return 1
            }
        "#;
        let mir = compile_to_mir(src).unwrap();
        let main = &mir.funcs[mir.main_id.0];
        let self_loop = main.blocks.iter().find(|bb| {
            matches!(
                bb.term,
                MirTerm::BranchSign { gt_bb, .. } if gt_bb == bb.id
            )
        });
        assert!(
            self_loop.is_some(),
            "expected rotated self-loop:\n{main:#?}"
        );
        let loop_bb = self_loop.unwrap();
        assert_eq!(
            loop_bb
                .stmts
                .iter()
                .filter(|s| !matches!(s, MirStmt::SourceLine(_) | MirStmt::LifetimeStart(_)))
                .count(),
            2
        );

        let tasm = crate::compile_to_tasm(src).unwrap();
        assert!(tasm.contains("BRS.27"));

        let tef = compile_to_tef(src).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(0));
    }

    #[test]
    fn small_leaf_inlining_eliminates_call_and_preserves_by_addr() {
        let src = r#"
            func bump_and_sum(var acc: i27, step: i27) -> i27 {
                acc += step * 2
                return acc + 1
            }

            func main() -> i27 {
                var total: i27 = 5
                var sum_ret: i27 = 0
                var i: i27 = 1
                while i <= 3 {
                    sum_ret += bump_and_sum(total, i)
                    i += 1
                }
                // total = 5 + 2 + 4 + 6 = 17; returns = 8 + 12 + 18 = 38
                if total == 17 && sum_ret == 38 { return 0 }
                return 1
            }
        "#;
        let mir = compile_to_mir(src).unwrap();
        assert_eq!(mir.funcs.len(), 1);
        let main = &mir.funcs[0];
        assert!(
            !main
                .blocks
                .iter()
                .flat_map(|bb| bb.stmts.iter())
                .any(|s| matches!(s, MirStmt::Call { .. })),
            "expected loop-hot leaf helper call to be inlined:\n{main:#?}"
        );

        let tef = compile_to_tef(src).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(0));
    }
}
