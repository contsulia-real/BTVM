use std::collections::VecDeque;

use crate::ast::BinaryOp;
use crate::mir::*;
use crate::types::TypeRegistry;

use super::liveness::{LiveRanges, add_term_reads, transfer_stmt_liveness};
use super::{
    is_pure_removable_write, locals_overlap, place_may_overlap, rewrite_term_targets, term_succs,
    trackable, visit_stmt_places, visit_term_places,
};

pub(super) fn simplify_trivial_branches(func: &mut MirFunc) -> bool {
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

pub(super) fn thread_empty_gotos(func: &mut MirFunc) -> bool {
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

pub(super) fn eliminate_dead_writes_with_live_out(
    bb: &mut BasicBlock,
    live_out: &LiveRanges,
    addr_taken: &[bool],
    all_trackable: &LiveRanges,
    ranges: &[(i64, i64)],
) -> bool {
    let mut live = live_out.clone();
    add_term_reads(&bb.term, &mut live, addr_taken, ranges);
    let mut keep = vec![true; bb.stmts.len()];

    for (idx, stmt) in bb.stmts.iter().enumerate().rev() {
        if let Some(dst) = is_pure_removable_write(stmt)
            && let Some(did) = trackable(dst, addr_taken)
            && !live.overlaps_local(did, ranges)
        {
            keep[idx] = false;
            continue;
        }
        transfer_stmt_liveness(stmt, &mut live, addr_taken, all_trackable, ranges);
    }

    if keep.iter().any(|&k| !k) {
        let mut iter = keep.into_iter();
        bb.stmts.retain(|_| iter.next().unwrap());
        true
    } else {
        false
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

pub(super) fn forward_single_use_temp_copies(
    bb: &mut BasicBlock,
    live_out: &LiveRanges,
    addr_taken: &[bool],
    all_trackable: &LiveRanges,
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
            transfer_stmt_liveness(
                &bb.stmts[copy_idx],
                &mut live,
                addr_taken,
                all_trackable,
                ranges,
            );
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
            transfer_stmt_liveness(
                &bb.stmts[copy_idx],
                &mut live,
                addr_taken,
                all_trackable,
                ranges,
            );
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
                    if let PlaceRoot::Local(target_id) = target.root
                        && locals_overlap(lid, target_id, ranges)
                    {
                        blocked = true;
                        break;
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
            transfer_stmt_liveness(
                &bb.stmts[copy_idx],
                &mut live,
                addr_taken,
                all_trackable,
                ranges,
            );
        }
    }

    if changed {
        let mut iter = keep.into_iter();
        bb.stmts.retain(|_| iter.next().unwrap());
    }
    changed
}

pub(super) fn eliminate_single_use_vec_temp_copies(
    func: &mut MirFunc,
    ranges: &[(i64, i64)],
) -> bool {
    let n = func.locals.len();
    if n == 0 {
        return false;
    }
    let mut ref_counts = vec![0u32; n];
    let mut ineligible = vec![false; n];

    let mut intervals: Vec<(i64, i64, usize)> = ranges
        .iter()
        .enumerate()
        .filter_map(|(id, &(s, e))| (s < e).then_some((s, e, id)))
        .collect();
    intervals.sort_unstable();
    let mut max_end = i64::MIN;
    let mut prev_id = None;
    for (s, e, id) in intervals {
        if s < max_end {
            ineligible[id] = true;
            if let Some(pid) = prev_id {
                ineligible[pid] = true;
            }
        }
        if e > max_end {
            max_end = e;
            prev_id = Some(id);
        }
    }

    for bb in &func.blocks {
        for stmt in &bb.stmts {
            match stmt {
                MirStmt::AddrOf { src, .. } => {
                    if let PlaceRoot::Local(id) = src.root {
                        ineligible[id.0] = true;
                    }
                }
                MirStmt::IndexAddr { base, .. } => {
                    if let PlaceRoot::Local(id) = base.root {
                        ineligible[id.0] = true;
                    }
                }
                MirStmt::DynamicIndexAddr { data_addr, .. } => {
                    if let PlaceRoot::Local(id) = data_addr.root {
                        ineligible[id.0] = true;
                    }
                }
                MirStmt::PtrOffset { ptr, .. } => {
                    if let PlaceRoot::Local(id) = ptr.root {
                        ineligible[id.0] = true;
                    }
                }
                MirStmt::AsmBlock { .. } => {
                    visit_stmt_places(stmt, |p, _| {
                        if let PlaceRoot::Local(id) | PlaceRoot::IndirectLocal(id) = p.root {
                            ineligible[id.0] = true;
                        }
                    });
                }
                MirStmt::Call { args, .. }
                | MirStmt::IfaceCall { args, .. }
                | MirStmt::ClosureCall { args, .. } => {
                    for arg in args {
                        if let CallArg::ByAddr(p) = arg
                            && let PlaceRoot::Local(id) = p.root
                        {
                            ineligible[id.0] = true;
                        }
                    }
                }
                _ => {}
            }
            visit_stmt_places(stmt, |p, _| match p.root {
                PlaceRoot::Local(id) => {
                    ref_counts[id.0] += 1;
                    if p.offset_trits != 0 || p.ty != func.locals[id.0].ty {
                        ineligible[id.0] = true;
                    }
                }
                PlaceRoot::IndirectLocal(id) => {
                    ineligible[id.0] = true;
                    ref_counts[id.0] += 1;
                }
                _ => {}
            });
        }
        visit_term_places(&bb.term, |p| match p.root {
            PlaceRoot::Local(id) => {
                ref_counts[id.0] += 1;
                if p.offset_trits != 0 || p.ty != func.locals[id.0].ty {
                    ineligible[id.0] = true;
                }
            }
            PlaceRoot::IndirectLocal(id) => {
                ineligible[id.0] = true;
                ref_counts[id.0] += 1;
            }
            _ => {}
        });
    }

    let mut changed = false;
    for bb in &mut func.blocks {
        if bb.stmts.len() < 2 {
            continue;
        }
        let mut keep = vec![true; bb.stmts.len()];
        let mut bb_changed = false;
        let mut i = 0usize;
        while i < bb.stmts.len() {
            let tmp = match &bb.stmts[i] {
                MirStmt::VecFillConstInt { dst, .. }
                | MirStmt::VecFillConstTrit { dst, .. }
                | MirStmt::VecFillConstBool { dst, .. }
                | MirStmt::VecUnary { dst, .. }
                | MirStmt::VecBinary { dst, .. } => *dst,
                _ => {
                    i += 1;
                    continue;
                }
            };
            let PlaceRoot::Local(tid) = tmp.root else {
                i += 1;
                continue;
            };
            if tmp.offset_trits != 0 || ineligible[tid.0] || ref_counts[tid.0] != 2 {
                i += 1;
                continue;
            }
            let mut next = i + 1;
            let mut blocked = false;
            while next < bb.stmts.len() {
                match bb.stmts[next] {
                    MirStmt::SourceLine(_) => next += 1,
                    MirStmt::LifetimeStart(lid) if lid != tid => next += 1,
                    MirStmt::Copy { .. } => break,
                    _ => {
                        blocked = true;
                        break;
                    }
                }
            }
            if blocked || next >= bb.stmts.len() {
                i += 1;
                continue;
            }
            let MirStmt::Copy { dst: target, src } = bb.stmts[next] else {
                i += 1;
                continue;
            };
            if src != tmp
                || target.ty != tmp.ty
                || !matches!(
                    target.root,
                    PlaceRoot::Local(_)
                        | PlaceRoot::Param(_)
                        | PlaceRoot::Global(_)
                        | PlaceRoot::ReturnSlot
                )
            {
                i += 1;
                continue;
            }
            let target_overlap_lifetime =
                (i + 1..next).any(|k| matches!(bb.stmts[k], MirStmt::LifetimeStart(lid) if matches!(target.root, PlaceRoot::Local(t_id) if locals_overlap(lid, t_id, ranges))));
            if target_overlap_lifetime {
                i += 1;
                continue;
            }
            let retargeted = match &mut bb.stmts[i] {
                MirStmt::VecFillConstInt { dst, .. }
                | MirStmt::VecFillConstTrit { dst, .. }
                | MirStmt::VecFillConstBool { dst, .. } => {
                    *dst = target;
                    true
                }
                MirStmt::VecUnary {
                    dst, src: u_src, ..
                } if !place_may_overlap(target, *u_src, ranges) || *u_src == target => {
                    *dst = target;
                    true
                }
                MirStmt::VecBinary { dst, lhs, rhs, .. }
                    if (!place_may_overlap(target, *lhs, ranges) || *lhs == target)
                        && (!place_may_overlap(target, *rhs, ranges) || *rhs == target) =>
                {
                    *dst = target;
                    true
                }
                _ => false,
            };
            if retargeted {
                keep[next] = false;
                bb_changed = true;
                changed = true;
                i = next + 1;
            } else {
                i += 1;
            }
        }
        if bb_changed {
            let mut iter = keep.into_iter();
            bb.stmts.retain(|_| iter.next().unwrap());
        }
    }
    changed
}

pub(super) fn compact_unused_locals(func: &mut MirFunc, types: &TypeRegistry) {
    let mut used = vec![false; func.locals.len()];
    for bb in &func.blocks {
        for stmt in &bb.stmts {
            visit_stmt_places(stmt, |p, _| {
                if let PlaceRoot::Local(id) | PlaceRoot::IndirectLocal(id) = p.root {
                    used[id.0] = true;
                }
            });
        }
        visit_term_places(&bb.term, |p| {
            if let PlaceRoot::Local(id) | PlaceRoot::IndirectLocal(id) = p.root {
                used[id.0] = true;
            }
        });
    }

    for bb in &mut func.blocks {
        bb.stmts
            .retain(|s| !matches!(s, MirStmt::LifetimeStart(lid) if !used[lid.0]));
    }

    let mut intervals: Vec<(i64, i64, LocalId)> = used
        .iter()
        .enumerate()
        .filter_map(|(idx, &is_used)| {
            if !is_used {
                return None;
            }
            let lid = LocalId(idx);
            let width = i64::from(types.width_trits(func.locals[idx].ty));
            if width <= 0 {
                return None;
            }
            let end = func.locals[idx].fp_neg_offset;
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

pub(super) fn prune_unreachable_funcs(
    mir: &mut MirProgram,
    extra_roots: &mut [crate::hir::FuncId],
) {
    if mir.funcs.is_empty() {
        return;
    }
    let num_funcs = mir.funcs.len();
    let num_vtables = mir.vtables.len();
    let mut reachable_funcs = vec![false; num_funcs];
    let mut reachable_vtables = vec![false; num_vtables];
    let mut queue = VecDeque::new();

    if extra_roots.is_empty() && mir.main_id.0 < num_funcs {
        reachable_funcs[mir.main_id.0] = true;
        queue.push_back(mir.main_id.0);
    }
    for &root in extra_roots.iter() {
        if root.0 < num_funcs && !reachable_funcs[root.0] {
            reachable_funcs[root.0] = true;
            queue.push_back(root.0);
        }
    }
    if mir.globals.iter().any(|g| g.extern_link.is_none()) {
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
                    MirStmt::Call { func, .. } | MirStmt::FuncAddr { func, .. } => {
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
                            if let MirAsmPart::Raw(text) = part
                                && text.contains("__fn_")
                            {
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
                    MirStmt::Call { func, .. } | MirStmt::FuncAddr { func, .. } => {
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

    for root in extra_roots.iter_mut() {
        if let Some(Some(new_id)) = func_remap.get(root.0) {
            *root = *new_id;
        }
    }
    mir.main_id = if mir.main_id.0 < func_remap.len() {
        func_remap[mir.main_id.0].unwrap_or(crate::hir::FuncId(0))
    } else {
        crate::hir::FuncId(0)
    };
    mir.funcs = new_funcs;
    mir.vtables = new_vtables;
}

pub(super) fn compact_unreachable_blocks(func: &mut MirFunc) {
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

pub(super) fn merge_linear_gotos(func: &mut MirFunc) -> bool {
    let n = func.blocks.len();
    if n < 2 {
        return false;
    }
    let mut dead = vec![false; n];
    let mut merged_any = false;
    loop {
        let mut preds = vec![0usize; n];
        for (idx, bb) in func.blocks.iter().enumerate() {
            if dead[idx] {
                continue;
            }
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
        for idx in 0..n {
            if dead[idx] {
                continue;
            }
            while let MirTerm::Goto(target) = func.blocks[idx].term {
                if target.0 == 0 || target.0 == idx || dead[target.0] || preds[target.0] != 1 {
                    break;
                }
                let stmts = std::mem::take(&mut func.blocks[target.0].stmts);
                let term = std::mem::replace(&mut func.blocks[target.0].term, MirTerm::Return);
                func.blocks[idx].stmts.extend(stmts);
                func.blocks[idx].term = term;
                dead[target.0] = true;
                preds[target.0] = 0;
                changed = true;
                merged_any = true;
            }
        }
        if !changed {
            break;
        }
    }
    merged_any
}
