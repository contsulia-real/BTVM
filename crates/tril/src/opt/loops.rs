use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::mir::*;
use crate::types::{Type, TypeRegistry};

use super::const_prop::{ConstVal, collect_addr_taken, int_width};
use super::liveness::{LiveRanges, compute_live_out};
use super::{
    compute_local_ranges, locals_overlap, rewrite_term_targets, term_succs, trackable,
    visit_stmt_places, visit_term_places,
};

fn compute_dominators(func: &MirFunc) -> (Vec<bool>, Vec<u64>, usize) {
    let n = func.blocks.len();
    if n == 0 {
        return (Vec::new(), Vec::new(), 0);
    }
    let words = n.div_ceil(64);
    let mut reachable = vec![false; n];
    let mut preds = vec![Vec::new(); n];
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

    let mut dom = vec![0u64; n * words];
    dom[0] = 1;
    let last_mask = if n.is_multiple_of(64) {
        u64::MAX
    } else {
        (1u64 << (n % 64)) - 1
    };
    for b in 1..n {
        if reachable[b] {
            let row = &mut dom[b * words..(b + 1) * words];
            row.fill(u64::MAX);
            row[words - 1] = last_mask;
        }
    }

    let mut new_dom = vec![0u64; words];
    loop {
        let mut changed = false;
        for b in 1..n {
            if !reachable[b] {
                continue;
            }
            let mut has_pred = false;
            for &p in &preds[b] {
                if !reachable[p] {
                    continue;
                }
                let p_row = &dom[p * words..(p + 1) * words];
                if !has_pred {
                    new_dom.copy_from_slice(p_row);
                    has_pred = true;
                } else {
                    for (slot, &w) in new_dom.iter_mut().zip(p_row) {
                        *slot &= w;
                    }
                }
            }
            if !has_pred {
                continue;
            }
            new_dom[b / 64] |= 1u64 << (b % 64);
            let row = &mut dom[b * words..(b + 1) * words];
            if row != new_dom.as_slice() {
                row.copy_from_slice(&new_dom);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    (reachable, dom, words)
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
        MirStmt::Call { args, .. }
        | MirStmt::IfaceCall { args, .. }
        | MirStmt::ClosureCall { args, .. } => {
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
            MirStmt::Call { args, .. }
            | MirStmt::IfaceCall { args, .. }
            | MirStmt::ClosureCall { args, .. } => args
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

pub(super) fn find_natural_loops(func: &MirFunc) -> Vec<(usize, BTreeSet<usize>)> {
    if func.blocks.len() < 2 {
        return Vec::new();
    }
    let (reachable, dom, words) = compute_dominators(func);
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
            let dominated = (dom[latch * words + header / 64] >> (header % 64)) & 1 != 0;
            if header == 0 || !dominated {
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

pub(super) fn hoist_loop_invariant_consts(func: &mut MirFunc, types: &TypeRegistry) -> bool {
    let loops = find_natural_loops(func);
    if loops.is_empty() {
        return false;
    }
    let mut ranges = compute_local_ranges(func, types);
    let addr_taken = collect_addr_taken(func, &ranges);
    let all_trackable = LiveRanges::all_trackable(&addr_taken, &ranges);
    let live_out = compute_live_out(func, &addr_taken, &all_trackable, &ranges);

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
                if t.0 == header { pre_bb } else { t }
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

pub(super) fn rotate_while_loops(func: &mut MirFunc) -> bool {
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
                    | MirStmt::ClosureCall { .. }
                    | MirStmt::SysMemMap { .. }
                    | MirStmt::SysMemUnmap { .. }
                    | MirStmt::StderrWriteAndTrap { .. }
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
