//! Submodule extracted from check.rs.

use super::*;

#[derive(Default)]
pub(super) struct FuncGlobalSummary {
    iface_calls: Vec<(crate::types::IfaceId, usize)>,
    iface_global_args: Vec<(IfaceId, usize, usize, VarId, Span)>,
    direct_reads: HashSet<VarId>,
    direct_writes: HashSet<VarId>,
    direct_callees: HashSet<FuncId>,
    borrow_sites: Vec<(FuncId, VarId, bool, Span)>,
}

pub(super) fn extract_global_root(expr: &TypedExpr) -> Option<VarId> {
    match &expr.kind {
        TypedExprKind::Var {
            id,
            is_global: true,
        } => Some(*id),
        TypedExprKind::FieldAccess { base, .. }
        | TypedExprKind::Index { target: base, .. }
        | TypedExprKind::SliceIndex { slice: base, .. }
        | TypedExprKind::ListIndex { target: base, .. } => extract_global_root(base),
        _ => None,
    }
}

pub(super) fn visit_argument_globals(arg: &TypedExpr, mut visit: impl FnMut(VarId, Span)) {
    match &arg.kind {
        TypedExprKind::SpreadSlice { source, .. } => {
            if let Some(id) = extract_global_root(source) {
                visit(id, arg.span);
            }
        }
        TypedExprKind::MakeSlice { elems, .. } => {
            for elem in elems.iter().filter(|e| e.ty.is_composite()) {
                if let Some(id) = extract_global_root(elem) {
                    visit(id, elem.span);
                }
            }
        }
        _ => {
            if let Some(id) = extract_global_root(arg) {
                visit(id, arg.span);
            }
        }
    }
}

pub(super) fn collect_place_globals(
    place: &TypedPlace,
    funcs: &[TypedFunc],
    out: &mut FuncGlobalSummary,
) {
    match &place.root {
        TypedPlaceRoot::Var { id, is_global } => {
            if *is_global {
                out.direct_writes.insert(*id);
            }
        }
        TypedPlaceRoot::Deref(ptr) => collect_expr_globals(ptr, funcs, out),
    }
    for step in &place.steps {
        match step {
            TypedPlaceStep::DynamicIndex { index, .. }
            | TypedPlaceStep::ListDynamicIndex { index, .. } => {
                collect_expr_globals(index, funcs, out);
            }
            TypedPlaceStep::StaticOffset(_) => {}
        }
    }
}

pub(super) fn collect_expr_globals(
    expr: &TypedExpr,
    funcs: &[TypedFunc],
    out: &mut FuncGlobalSummary,
) {
    match &expr.kind {
        TypedExprKind::SpreadSlice { source, .. } | TypedExprKind::SliceLen { slice: source } => {
            collect_expr_globals(source, funcs, out)
        }
        TypedExprKind::IntConst(_)
        | TypedExprKind::TritConst(_)
        | TypedExprKind::BoolConst(_)
        | TypedExprKind::StringLit(_)
        | TypedExprKind::FloatConst(_)
        | TypedExprKind::NullPtr
        | TypedExprKind::Move { .. } => {}
        TypedExprKind::Var { id, is_global } => {
            if *is_global {
                out.direct_reads.insert(*id);
            }
        }
        TypedExprKind::Deref { ptr }
        | TypedExprKind::PtrAddr { ptr }
        | TypedExprKind::PtrIsNull { ptr } => {
            collect_expr_globals(ptr, funcs, out);
        }
        TypedExprKind::PtrOffset { ptr, count, .. } => {
            collect_expr_globals(ptr, funcs, out);
            collect_expr_globals(count, funcs, out);
        }
        TypedExprKind::PtrOf { place } => match &place.root {
            TypedPlaceRoot::Var { id, is_global } => {
                if *is_global {
                    out.direct_reads.insert(*id);
                    out.direct_writes.insert(*id);
                }
            }
            TypedPlaceRoot::Deref(p) => collect_expr_globals(p, funcs, out),
        },
        TypedExprKind::UnsafeBlock { block, val } => {
            collect_block_globals(block, funcs, out);
            if let Some(v) = val {
                collect_expr_globals(v, funcs, out);
            }
        }
        TypedExprKind::Try {
            expr, convert_err, ..
        } => {
            out.direct_callees.extend(convert_err);
            collect_expr_globals(expr, funcs, out);
        }
        TypedExprKind::IfaceCall {
            receiver,
            iface_id,
            method_idx,
            args,
        } => {
            out.iface_calls.push((*iface_id, *method_idx));
            collect_expr_globals(receiver, funcs, out);
            for (index, arg) in args.iter().enumerate() {
                visit_argument_globals(arg, |id, span| {
                    out.direct_reads.insert(id);
                    out.iface_global_args
                        .push((*iface_id, *method_idx, index, id, span));
                });
                collect_expr_globals(arg, funcs, out);
            }
        }
        TypedExprKind::MakeIfaceView {
            expr: base, is_var, ..
        } => {
            if *is_var {
                out.direct_writes.extend(extract_global_root(base));
            }
            collect_expr_globals(base, funcs, out);
        }
        TypedExprKind::MakeClosure { env, .. } => {
            if let Some(e) = env {
                collect_expr_globals(e, funcs, out);
            }
        }
        TypedExprKind::ClosureCall { callee, args, .. } => {
            collect_expr_globals(callee, funcs, out);
            for arg in args {
                collect_expr_globals(arg, funcs, out);
            }
        }
        TypedExprKind::FieldAccess { base, .. }
        | TypedExprKind::Unary { expr: base, .. }
        | TypedExprKind::RawHash(base)
        | TypedExprKind::Cast { expr: base, .. }
        | TypedExprKind::VecRepeat { value: base, .. }
        | TypedExprKind::VecSum { vec: base, .. }
        | TypedExprKind::VecLen { vec: base, .. } => {
            collect_expr_globals(base, funcs, out);
        }
        TypedExprKind::ListOp { op, args, .. } => {
            if matches!(
                op,
                ListOp::Push
                    | ListOp::TryPush
                    | ListOp::Clear
                    | ListOp::Pop
                    | ListOp::Insert
                    | ListOp::Remove
                    | ListOp::Swap
                    | ListOp::Reserve
                    | ListOp::ExtendMove
                    | ListOp::ExtendCopy
            ) {
                out.direct_writes.extend(extract_global_root(&args[0]));
            }
            if *op == ListOp::ExtendMove {
                out.direct_writes.extend(extract_global_root(&args[1]));
            }
            for arg in args {
                collect_expr_globals(arg, funcs, out);
            }
        }
        TypedExprKind::MakeSlice { elems, .. }
        | TypedExprKind::StringOp { args: elems, .. }
        | TypedExprKind::RangeOp { args: elems, .. }
        | TypedExprKind::VecLit { elems, .. } => {
            for e in elems {
                collect_expr_globals(e, funcs, out);
            }
        }
        TypedExprKind::Index { target, index, .. }
        | TypedExprKind::SliceIndex {
            slice: target,
            index,
            ..
        }
        | TypedExprKind::ListIndex { target, index, .. } => {
            collect_expr_globals(target, funcs, out);
            collect_expr_globals(index, funcs, out);
        }
        TypedExprKind::StructLit { fields, .. } => {
            for (_, fexpr) in fields {
                collect_expr_globals(fexpr, funcs, out);
            }
        }
        TypedExprKind::EnumConstruct { args, .. } => {
            for (_, aexpr) in args {
                collect_expr_globals(aexpr, funcs, out);
            }
        }
        TypedExprKind::Cmp3 { lhs, rhs }
        | TypedExprKind::Binary { lhs, rhs, .. }
        | TypedExprKind::VecDot { lhs, rhs, .. }
        | TypedExprKind::VecTDot { lhs, rhs, .. } => {
            collect_expr_globals(lhs, funcs, out);
            collect_expr_globals(rhs, funcs, out);
        }
        TypedExprKind::VecSelect3 {
            mask,
            neg,
            zero,
            pos,
            ..
        } => {
            collect_expr_globals(mask, funcs, out);
            collect_expr_globals(neg, funcs, out);
            collect_expr_globals(zero, funcs, out);
            collect_expr_globals(pos, funcs, out);
        }
        TypedExprKind::Panic { msg, .. } => {
            collect_expr_globals(msg, funcs, out);
        }
        TypedExprKind::Assert { cond, fail_msg, .. } => {
            collect_expr_globals(cond, funcs, out);
            collect_expr_globals(fail_msg, funcs, out);
        }
        TypedExprKind::AssertEq(spec) => {
            collect_expr_globals(&spec.lhs, funcs, out);
            collect_expr_globals(&spec.rhs, funcs, out);
            if let Some(m) = &spec.msg {
                collect_expr_globals(m, funcs, out);
            }
            for fid in [spec.cmp_func, spec.display_func].into_iter().flatten() {
                out.direct_callees.insert(fid);
            }
        }
        TypedExprKind::Call {
            func: callee_id,
            args,
        } => {
            out.direct_callees.insert(*callee_id);
            let callee = &funcs[callee_id.0];
            for (arg, pid) in args.iter().zip(&callee.params) {
                let pvar = &callee.locals[pid.0];
                if pvar.is_var || pvar.ty.is_composite() || matches!(pvar.ty, Type::Slice(_)) {
                    visit_argument_globals(arg, |gid, span| {
                        out.direct_reads.insert(gid);
                        if pvar.is_var {
                            out.direct_writes.insert(gid);
                        }
                        out.borrow_sites.push((*callee_id, gid, pvar.is_var, span));
                    });
                }
                collect_expr_globals(arg, funcs, out);
            }
        }
        TypedExprKind::IfExpr {
            cond,
            then_block,
            then_val,
            else_block,
            else_val,
        } => {
            collect_expr_globals(cond, funcs, out);
            collect_block_globals(then_block, funcs, out);
            collect_expr_globals(then_val, funcs, out);
            collect_block_globals(else_block, funcs, out);
            collect_expr_globals(else_val, funcs, out);
        }
        TypedExprKind::MatchExpr {
            scrutinee, arms, ..
        } => {
            collect_match_globals(scrutinee, arms, funcs, out);
        }
    }
}

pub(super) fn collect_match_globals(
    scrutinee: &TypedExpr,
    arms: &[TypedMatchArm],
    funcs: &[TypedFunc],
    out: &mut FuncGlobalSummary,
) {
    collect_expr_globals(scrutinee, funcs, out);
    for arm in arms {
        match &arm.pattern {
            TypedPattern::ConstVar {
                id,
                is_global: true,
                ..
            } => {
                out.direct_reads.insert(*id);
            }
            TypedPattern::Predicate { func: pred_id, .. } => {
                out.direct_callees.insert(*pred_id);
                let pred_fn = &funcs[pred_id.0];
                let param_ty = pred_fn.locals[pred_fn.params[0].0].ty;
                if param_ty.is_composite()
                    && let Some(gid) = extract_global_root(scrutinee)
                {
                    out.direct_reads.insert(gid);
                    out.borrow_sites
                        .push((*pred_id, gid, false, scrutinee.span));
                }
            }
            _ => {}
        }
        collect_block_globals(&arm.body, funcs, out);
        if let Some(res) = &arm.result {
            collect_expr_globals(res, funcs, out);
        }
    }
}

pub(super) fn collect_block_globals(
    block: &TypedBlock,
    funcs: &[TypedFunc],
    out: &mut FuncGlobalSummary,
) {
    for stmt in &block.stmts {
        match stmt {
            TypedStmt::Assign { target, value } => {
                collect_place_globals(target, funcs, out);
                collect_expr_globals(value, funcs, out);
            }
            TypedStmt::CompoundAssign { target, value, .. } => {
                if let TypedPlaceRoot::Var {
                    id,
                    is_global: true,
                } = &target.root
                {
                    out.direct_reads.insert(*id);
                }
                collect_place_globals(target, funcs, out);
                collect_expr_globals(value, funcs, out);
            }
            TypedStmt::If {
                cond,
                then_block,
                else_block,
            } => {
                collect_expr_globals(cond, funcs, out);
                collect_block_globals(then_block, funcs, out);
                if let Some(eb) = else_block {
                    collect_block_globals(eb, funcs, out);
                }
            }
            TypedStmt::While { cond, body } => {
                collect_expr_globals(cond, funcs, out);
                collect_block_globals(body, funcs, out);
            }
            TypedStmt::Loop { body } | TypedStmt::Unsafe(body) => {
                collect_block_globals(body, funcs, out);
            }
            TypedStmt::For { iter, body, .. } => {
                collect_expr_globals(iter, funcs, out);
                collect_block_globals(body, funcs, out);
            }
            TypedStmt::TupleDestruct { init, .. } => {
                collect_expr_globals(init, funcs, out);
            }
            TypedStmt::Asm { parts } => {
                for p in parts {
                    if let TypedAsmPart::Slot {
                        root,
                        is_global: true,
                        ..
                    } = p
                    {
                        out.direct_reads.insert(*root);
                        out.direct_writes.insert(*root);
                    }
                }
            }
            TypedStmt::Match {
                scrutinee, arms, ..
            } => {
                collect_match_globals(scrutinee, arms, funcs, out);
            }
            TypedStmt::Return { value: Some(v) } | TypedStmt::Expr(v) => {
                collect_expr_globals(v, funcs, out);
            }
            TypedStmt::Break | TypedStmt::Continue | TypedStmt::Return { value: None } => {}
        }
    }
}

/// Rejects global borrows whose callee (directly or transitively) accesses the same global directly,
/// preserving §5.2 exclusive mutable borrow guarantees across global aliasing.
pub(super) fn verify_global_borrow_exclusivity(
    funcs: &[TypedFunc],
    globals: &[TypedGlobal],
    types: &TypeRegistry,
    global_views: GlobalViewChecks,
) -> Result<(), CompileError> {
    let n = funcs.len();
    let mut summaries: Vec<FuncGlobalSummary> = Vec::with_capacity(n);
    for f in funcs {
        let mut s = FuncGlobalSummary::default();
        collect_block_globals(&f.body, funcs, &mut s);
        for &(iface, slot, index, id, span) in &s.iface_global_args {
            let (mode, ty) = types.ifaces[iface.0].methods[slot].params[index];
            let mutable = mode == ParamMode::Var;
            if mutable {
                s.direct_writes.insert(id);
            }
            if mutable || ty.is_composite() || matches!(ty, Type::Slice(_)) {
                s.borrow_sites.extend(
                    BorrowCall::Dynamic(iface, slot)
                        .targets(types)
                        .map(|callee| (callee, id, mutable, span)),
                );
            }
        }
        for (iface, slot) in &s.iface_calls {
            s.direct_callees
                .extend(BorrowCall::Dynamic(*iface, *slot).targets(types));
        }
        summaries.push(s);
    }

    let mut trans_reads: Vec<HashSet<VarId>> = vec![HashSet::new(); n];
    let mut trans_writes: Vec<HashSet<VarId>> = vec![HashSet::new(); n];
    for root_id in 0..n {
        let mut visited = vec![false; n];
        let mut stack = vec![root_id];
        visited[root_id] = true;
        while let Some(cur) = stack.pop() {
            trans_reads[root_id].extend(&summaries[cur].direct_reads);
            trans_writes[root_id].extend(&summaries[cur].direct_writes);
            for &callee in &summaries[cur].direct_callees {
                if !visited[callee.0] {
                    visited[callee.0] = true;
                    stack.push(callee.0);
                }
            }
        }
    }

    for summary in &summaries {
        for &(callee_id, gid, is_var_borrow, span) in &summary.borrow_sites {
            let gname = &globals[gid.0].name;
            if is_var_borrow {
                if trans_reads[callee_id.0].contains(&gid)
                    || trans_writes[callee_id.0].contains(&gid)
                {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "cannot pass global '{gname}' as mutable `var` borrow while callee accesses '{gname}' directly"
                        ),
                    ));
                }
            } else if trans_writes[callee_id.0].contains(&gid) {
                return Err(CompileError::new(
                    span,
                    format!(
                        "cannot borrow global '{gname}' while callee mutates '{gname}' directly"
                    ),
                ));
            }
        }
    }

    global_views.verify(funcs.len(), types, globals, &trans_reads, &trans_writes)
}
