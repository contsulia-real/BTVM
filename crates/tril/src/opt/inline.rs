use std::collections::BTreeSet;

use crate::mir::*;
use crate::types::TypeRegistry;

use super::loops::find_natural_loops;
use super::{optimize_func, visit_stmt_places, visit_term_places};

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
                MirStmt::Call { .. }
                    | MirStmt::IfaceCall { .. }
                    | MirStmt::ClosureCall { .. }
                    | MirStmt::AsmBlock { .. }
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
    main_id: crate::hir::FuncId,
    types: &TypeRegistry,
) -> bool {
    if callee.id == main_id
        || callee.symbol == "__init_globals"
        || callee.extern_link.is_some()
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
    real_stmts <= 48 && callee_uses_valid_roots(callee, types)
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
        | MirStmt::FuncAddr { dst, .. }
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
        }
        | MirStmt::StderrWriteAndTrap {
            sys_buf,
            data_addr: addr,
            len: len_trits,
            ..
        } => {
            rp(sys_buf);
            rp(addr);
            rp(len_trits);
        }
        MirStmt::LifetimeStart(lid) => {
            *lid = local_remap[lid.0];
        }
        MirStmt::SourceLine(_) => {}
        MirStmt::AsmBlock { .. }
        | MirStmt::IfaceCall { .. }
        | MirStmt::ClosureCall { .. }
        | MirStmt::Call { .. } => {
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
    snapshot: &[Option<MirFunc>],
    caller_id: crate::hir::FuncId,
    loop_bbs: &mut Option<BTreeSet<usize>>,
) -> Option<(usize, usize, crate::hir::FuncId)> {
    if caller.blocks.len() > 160 {
        return None;
    }
    let has_candidate = caller.blocks.iter().any(|bb| {
        bb.stmts.iter().any(|stmt| {
            matches!(
                stmt,
                MirStmt::Call { func, args, .. }
                    if *func != caller_id
                        && snapshot[func.0]
                            .as_ref()
                            .is_some_and(|callee| call_matches_callee(args, callee))
            )
        })
    });
    if !has_candidate {
        return None;
    }
    let loops = loop_bbs.get_or_insert_with(|| {
        let mut set = BTreeSet::new();
        for (_, blocks) in find_natural_loops(caller) {
            set.extend(blocks);
        }
        set
    });
    for (bb_idx, bb) in caller.blocks.iter().enumerate() {
        if !loops.contains(&bb_idx) {
            continue;
        }
        for (stmt_idx, stmt) in bb.stmts.iter().enumerate() {
            if let MirStmt::Call { func, args, .. } = stmt
                && *func != caller_id
                && let Some(callee) = snapshot[func.0].as_ref()
                && call_matches_callee(args, callee)
            {
                return Some((bb_idx, stmt_idx, *func));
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
    if let (Some(dst_place), Some(rlid)) = (dst, ret_local)
        && ret_width > 0
    {
        cont_stmts.push(MirStmt::Copy {
            dst: dst_place,
            src: Place::local(rlid, callee.return_type),
        });
    }
    cont_stmts.extend(tail_stmts);
    caller.blocks.push(BasicBlock {
        id: cont_bb,
        stmts: cont_stmts,
        term: orig_term,
    });
    true
}

pub(super) fn inline_small_funcs(mir: &mut MirProgram, types: &TypeRegistry) {
    for _round in 0..2 {
        let snapshot: Vec<Option<MirFunc>> = mir
            .funcs
            .iter()
            .map(|f| is_inlineable_callee(f, mir.main_id, types).then(|| f.clone()))
            .collect();
        if snapshot.iter().all(Option::is_none) {
            break;
        }
        let mut inlined_any = false;
        for caller_idx in 0..mir.funcs.len() {
            if mir.funcs[caller_idx].extern_link.is_some() {
                continue;
            }
            let caller_id = mir.funcs[caller_idx].id;
            let mut did_caller = false;
            let mut loop_bbs: Option<BTreeSet<usize>> = None;
            for _ in 0..24 {
                let Some((bb_idx, call_idx, callee_id)) = find_inlineable_call(
                    &mir.funcs[caller_idx],
                    &snapshot,
                    caller_id,
                    &mut loop_bbs,
                ) else {
                    break;
                };
                let callee = snapshot[callee_id.0].as_ref().unwrap();
                if try_inline_call_in_func(
                    &mut mir.funcs[caller_idx],
                    bb_idx,
                    call_idx,
                    callee,
                    types,
                ) {
                    did_caller = true;
                    inlined_any = true;
                    loop_bbs = None;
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
