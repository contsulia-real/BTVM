use std::collections::HashSet;

use crate::ast::BinaryOp;
use crate::mir::*;
use crate::types::Type;

use super::liveness::LiveRanges;
use super::{locals_overlap, place_overlaps_local, trackable};

fn is_brcmp_scalar_ty(ty: Type) -> bool {
    matches!(
        ty,
        Type::Trit | Type::Bool | Type::I3 | Type::I9 | Type::I27
    )
}

pub(super) fn fuse_compare_branches(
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
