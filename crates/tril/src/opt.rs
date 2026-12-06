//! Conservative intra-block and cross-block TCIM-MIR optimization passes.
//!
//! Runs after lower::lower_program and before codegen::emit_tasm without changing
//! trap behavior, AsmBlock barriers, or aliasing semantics.

use crate::ast::BinaryOp;
use crate::mir::*;
use crate::types::{Type, TypeRegistry};

mod branch_fusion;
mod const_prop;
mod inline;
mod layout;
mod liveness;
mod loops;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_loops;

use branch_fusion::fuse_compare_branches;
use const_prop::{collect_addr_taken, compute_block_entry_consts, optimize_block};
use inline::inline_small_funcs;
use layout::{
    compact_unreachable_blocks, compact_unused_locals, eliminate_dead_writes_with_live_out,
    eliminate_single_use_vec_temp_copies, forward_single_use_temp_copies, merge_linear_gotos,
    prune_unreachable_funcs, simplify_trivial_branches, thread_empty_gotos,
};
use liveness::{LiveRanges, compute_live_out};
use loops::{hoist_loop_invariant_consts, rotate_while_loops};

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
    optimize_program_with_roots(mir, &[]);
}

pub fn optimize_program_with_roots(mir: &mut MirProgram, extra_roots: &[crate::hir::FuncId]) {
    let mut roots = extra_roots.to_vec();
    prune_unreachable_funcs(mir, &mut roots);
    let types = mir.types.clone();
    for func in &mut mir.funcs {
        if func.extern_link.is_none() {
            optimize_func(func, &types);
        }
    }
    inline_small_funcs(mir, &types);
    prune_unreachable_funcs(mir, &mut roots);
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
    let all_trackable = LiveRanges::all_trackable(&addr_taken, &ranges);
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

        let live_out = compute_live_out(func, &addr_taken, &all_trackable, &ranges);
        for (idx, bb) in func.blocks.iter_mut().enumerate() {
            changed |= eliminate_dead_writes_with_live_out(
                bb,
                &live_out[idx],
                &addr_taken,
                &all_trackable,
                &ranges,
            );
            changed |= fuse_compare_branches(bb, &live_out[idx], &addr_taken, &ranges);
            changed |= forward_single_use_temp_copies(
                bb,
                &live_out[idx],
                &addr_taken,
                &all_trackable,
                &ranges,
            );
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
    let ranges = compute_local_ranges(func, types);
    eliminate_single_use_vec_temp_copies(func, &ranges);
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

fn is_direct_place(p: Place) -> bool {
    !matches!(
        p.root,
        PlaceRoot::IndirectLocal(_) | PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr
    )
}

fn is_pure_removable_write(stmt: &MirStmt) -> Option<Place> {
    match stmt {
        MirStmt::ConstInt { dst, .. }
        | MirStmt::ConstBool { dst, .. }
        | MirStmt::ConstTrit { dst, .. }
        | MirStmt::ConstFloat { dst, .. } => Some(*dst),
        MirStmt::Copy { dst, src }
        | MirStmt::Unary { dst, src, .. }
        | MirStmt::WidenInt { dst, src }
        | MirStmt::NarrowInt { dst, src }
        | MirStmt::BoolToTrit { dst, src }
        | MirStmt::IntToFloat { dst, src }
        | MirStmt::FloatCvt { dst, src }
            if is_direct_place(*src) =>
        {
            Some(*dst)
        }
        MirStmt::Binary { dst, op, lhs, rhs }
            if !matches!(op, BinaryOp::Div | BinaryOp::Mod)
                && is_direct_place(*lhs)
                && is_direct_place(*rhs) =>
        {
            Some(*dst)
        }
        MirStmt::Cmp3 { dst, lhs, rhs } if is_direct_place(*lhs) && is_direct_place(*rhs) => {
            Some(*dst)
        }
        _ => None,
    }
}

fn trackable(place: Place, addr_taken: &[bool]) -> Option<LocalId> {
    match place.root {
        PlaceRoot::Local(id)
            if place.offset_trits == 0
                && !addr_taken[id.0]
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

fn place_overlaps_local(place: Place, target: LocalId, ranges: &[(i64, i64)]) -> bool {
    match place.root {
        PlaceRoot::Local(id) | PlaceRoot::IndirectLocal(id) => locals_overlap(id, target, ranges),
        _ => false,
    }
}

fn stmt_may_trap_or_call(stmt: &MirStmt) -> bool {
    matches!(
        stmt,
        MirStmt::Call { .. }
            | MirStmt::IfaceCall { .. }
            | MirStmt::ClosureCall { .. }
            | MirStmt::CopyDynamic { .. }
            | MirStmt::SysMemMap { .. }
            | MirStmt::SysMemUnmap { .. }
            | MirStmt::StderrWriteAndTrap { .. }
            | MirStmt::BoundsCheck { .. }
            | MirStmt::DynamicBoundsCheck { .. }
            | MirStmt::Binary {
                op: BinaryOp::Div | BinaryOp::Mod,
                ..
            }
    )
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

fn visit_stmt_places(stmt: &MirStmt, mut visit: impl FnMut(Place, bool)) {
    match stmt {
        MirStmt::ConstString { dst, .. }
        | MirStmt::ConstInt { dst, .. }
        | MirStmt::ConstTrit { dst, .. }
        | MirStmt::ConstBool { dst, .. }
        | MirStmt::ConstFloat { dst, .. }
        | MirStmt::ZeroRange { dst, .. }
        | MirStmt::VtableAddr { dst, .. }
        | MirStmt::FuncAddr { dst, .. }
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
        }
        | MirStmt::StderrWriteAndTrap {
            sys_buf,
            data_addr: addr,
            len: len_trits,
            ..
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
        }
        | MirStmt::ClosureCall {
            dst,
            callee: receiver,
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
