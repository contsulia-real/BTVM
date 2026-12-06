use super::super::*;

pub(in crate::lower) fn block_may_read_place(
    ctx: &LowerCtx<'_>,
    block: &TypedBlock,
    place: Place,
) -> bool {
    for stmt in &block.stmts {
        match stmt {
            TypedStmt::Assign { target, value } => {
                let deref_reads = match &target.root {
                    TypedPlaceRoot::Deref(p) => ctx.expr_may_read_place(p, place),
                    TypedPlaceRoot::Var { .. } => false,
                };
                if deref_reads
                    || target.steps.iter().any(|s| match s {
                        TypedPlaceStep::DynamicIndex { index, .. }
                        | TypedPlaceStep::ListDynamicIndex { index, .. } => {
                            ctx.expr_may_read_place(index, place)
                        }
                        TypedPlaceStep::StaticOffset(_) => false,
                    })
                    || ctx.expr_may_read_place(value, place)
                {
                    return true;
                }
            }
            TypedStmt::CompoundAssign { target, value, .. } => {
                if typed_place_may_alias(ctx, target, place)
                    || target.steps.iter().any(|s| match s {
                        TypedPlaceStep::DynamicIndex { index, .. }
                        | TypedPlaceStep::ListDynamicIndex { index, .. } => {
                            ctx.expr_may_read_place(index, place)
                        }
                        TypedPlaceStep::StaticOffset(_) => false,
                    })
                    || ctx.expr_may_read_place(value, place)
                {
                    return true;
                }
            }
            TypedStmt::Expr(value) => {
                if ctx.expr_may_read_place(value, place) {
                    return true;
                }
            }
            TypedStmt::If {
                cond,
                then_block,
                else_block,
            } => {
                if ctx.expr_may_read_place(cond, place)
                    || block_may_read_place(ctx, then_block, place)
                    || else_block
                        .as_ref()
                        .is_some_and(|eb| block_may_read_place(ctx, eb, place))
                {
                    return true;
                }
            }
            TypedStmt::While { cond, body } => {
                if ctx.expr_may_read_place(cond, place) || block_may_read_place(ctx, body, place) {
                    return true;
                }
            }
            TypedStmt::Loop { body } | TypedStmt::Unsafe(body) => {
                if block_may_read_place(ctx, body, place) {
                    return true;
                }
            }
            TypedStmt::For { iter, body, .. } => {
                if ctx.expr_may_read_place(iter, place) || block_may_read_place(ctx, body, place) {
                    return true;
                }
            }
            TypedStmt::TupleDestruct { init, .. } => {
                if ctx.expr_may_read_place(init, place) {
                    return true;
                }
            }
            TypedStmt::Asm { .. } => return true,
            TypedStmt::Match {
                scrutinee, arms, ..
            } => {
                if ctx.expr_may_read_place(scrutinee, place)
                    || arms.iter().any(|a| {
                        ctx.pattern_may_read_place(&a.pattern, place)
                            || block_may_read_place(ctx, &a.body, place)
                    })
                {
                    return true;
                }
            }
            TypedStmt::Return { value: Some(v) } => {
                if ctx.expr_may_read_place(v, place) {
                    return true;
                }
            }
            TypedStmt::Break | TypedStmt::Continue | TypedStmt::Return { value: None } => {}
        }
    }
    false
}

pub(in crate::lower) fn typed_place_may_alias(
    ctx: &LowerCtx<'_>,
    target: &TypedPlace,
    place: Place,
) -> bool {
    let base_ty = target.ty;
    let base = match &target.root {
        TypedPlaceRoot::Var { id, is_global } => ctx.var_place(*id, *is_global, base_ty),
        TypedPlaceRoot::Deref(_) => {
            return matches!(
                place.root,
                PlaceRoot::Global(_)
                    | PlaceRoot::IndirectParam(_)
                    | PlaceRoot::IndirectLocal(_)
                    | PlaceRoot::SretPtr
            );
        }
    };
    let has_dyn = target.steps.iter().any(|s| {
        matches!(
            s,
            TypedPlaceStep::DynamicIndex { .. } | TypedPlaceStep::ListDynamicIndex { .. }
        )
    });
    if !has_dyn {
        let mut off = 0i64;
        for s in &target.steps {
            if let TypedPlaceStep::StaticOffset(d) = s {
                off += i64::from(*d);
            }
        }
        return ctx.places_may_alias(base.project(off, target.ty), place);
    }
    base.root == place.root
        || matches!(
            (base.root, place.root),
            (
                PlaceRoot::Global(_),
                PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr
            ) | (
                PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr,
                PlaceRoot::Global(_)
            ) | (PlaceRoot::IndirectLocal(_), _)
                | (_, PlaceRoot::IndirectLocal(_))
        )
}

pub(in crate::lower) fn block_may_mutate_place(
    ctx: &LowerCtx<'_>,
    block: &TypedBlock,
    place: Place,
) -> bool {
    if (!block.owned_locals.is_empty()
        || block
            .stmts
            .iter()
            .any(|s| matches!(s, TypedStmt::Expr(e) if ctx.types.needs_drop(e.ty))))
        && matches!(
            place.root,
            PlaceRoot::Global(_)
                | PlaceRoot::IndirectParam(_)
                | PlaceRoot::IndirectLocal(_)
                | PlaceRoot::SretPtr
        )
    {
        return true;
    }
    for stmt in &block.stmts {
        match stmt {
            TypedStmt::Assign { target, value }
            | TypedStmt::CompoundAssign { target, value, .. } => {
                let deref_mut = match &target.root {
                    TypedPlaceRoot::Deref(p) => ctx.expr_may_mutate_place(p, place),
                    TypedPlaceRoot::Var { .. } => false,
                };
                if deref_mut
                    || typed_place_may_alias(ctx, target, place)
                    || target.steps.iter().any(|s| match s {
                        TypedPlaceStep::DynamicIndex { index, .. }
                        | TypedPlaceStep::ListDynamicIndex { index, .. } => {
                            ctx.expr_may_mutate_place(index, place)
                        }
                        TypedPlaceStep::StaticOffset(_) => false,
                    })
                    || ctx.expr_may_mutate_place(value, place)
                {
                    return true;
                }
            }
            TypedStmt::Expr(value) => {
                if ctx.expr_may_mutate_place(value, place) {
                    return true;
                }
            }
            TypedStmt::If {
                cond,
                then_block,
                else_block,
            } => {
                if ctx.expr_may_mutate_place(cond, place)
                    || block_may_mutate_place(ctx, then_block, place)
                    || else_block
                        .as_ref()
                        .is_some_and(|eb| block_may_mutate_place(ctx, eb, place))
                {
                    return true;
                }
            }
            TypedStmt::While { cond, body } => {
                if ctx.expr_may_mutate_place(cond, place)
                    || block_may_mutate_place(ctx, body, place)
                {
                    return true;
                }
            }
            TypedStmt::Loop { body } | TypedStmt::Unsafe(body) => {
                if block_may_mutate_place(ctx, body, place) {
                    return true;
                }
            }
            TypedStmt::For { iter, body, .. } => {
                if ctx.expr_may_mutate_place(iter, place)
                    || block_may_mutate_place(ctx, body, place)
                {
                    return true;
                }
            }
            TypedStmt::TupleDestruct { init, .. } => {
                if ctx.expr_may_mutate_place(init, place) {
                    return true;
                }
            }
            TypedStmt::Asm { .. } => return true,
            TypedStmt::Match {
                scrutinee, arms, ..
            } => {
                if ctx.expr_may_mutate_place(scrutinee, place)
                    || arms.iter().any(|a| {
                        ctx.pattern_may_mutate_place(&a.pattern, place)
                            || block_may_mutate_place(ctx, &a.body, place)
                    })
                {
                    return true;
                }
            }
            TypedStmt::Return { value: Some(v) } => {
                if ctx.expr_may_mutate_place(v, place) {
                    return true;
                }
            }
            TypedStmt::Break | TypedStmt::Continue | TypedStmt::Return { value: None } => {}
        }
    }
    false
}

pub(in crate::lower) fn block_has_control_or_side_effects(
    ctx: &LowerCtx<'_>,
    block: &TypedBlock,
) -> bool {
    for stmt in &block.stmts {
        match stmt {
            TypedStmt::Assign { .. }
            | TypedStmt::CompoundAssign { .. }
            | TypedStmt::Asm { .. }
            | TypedStmt::Return { .. }
            | TypedStmt::Break
            | TypedStmt::Continue => return true,
            TypedStmt::Expr(value) => {
                if ctx.expr_has_control_or_side_effects(value) {
                    return true;
                }
            }
            TypedStmt::If {
                cond,
                then_block,
                else_block,
            } => {
                if ctx.expr_has_control_or_side_effects(cond)
                    || block_has_control_or_side_effects(ctx, then_block)
                    || else_block
                        .as_ref()
                        .is_some_and(|eb| block_has_control_or_side_effects(ctx, eb))
                {
                    return true;
                }
            }
            TypedStmt::While { cond, body } => {
                if ctx.expr_has_control_or_side_effects(cond)
                    || block_has_control_or_side_effects(ctx, body)
                {
                    return true;
                }
            }
            TypedStmt::Loop { body } | TypedStmt::Unsafe(body) => {
                if block_has_control_or_side_effects(ctx, body) {
                    return true;
                }
            }
            TypedStmt::For { iter, body, .. } => {
                if ctx.expr_has_control_or_side_effects(iter)
                    || block_has_control_or_side_effects(ctx, body)
                {
                    return true;
                }
            }
            TypedStmt::TupleDestruct { .. } => return true,
            TypedStmt::Match {
                scrutinee, arms, ..
            } => {
                if ctx.expr_has_control_or_side_effects(scrutinee)
                    || arms.iter().any(|a| {
                        LowerCtx::pattern_has_side_effects(&a.pattern)
                            || block_has_control_or_side_effects(ctx, &a.body)
                    })
                {
                    return true;
                }
            }
        }
    }
    false
}
