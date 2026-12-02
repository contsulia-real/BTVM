//! Submodule extracted from parent module.

use super::*;

impl<'a> LowerCtx<'a> {
    pub(super) fn places_may_alias(&self, a: Place, b: Place) -> bool {
        let wa = i64::from(self.types.width_trits(a.ty));
        let wb = i64::from(self.types.width_trits(b.ty));
        if wa == 0 || wb == 0 {
            return false;
        }
        match (a.root, b.root) {
            (r1, r2) if r1 == r2 => {
                if matches!(r1, PlaceRoot::IndirectLocal(_)) {
                    return true;
                }
                let a_end = a.offset_trits + wa;
                let b_end = b.offset_trits + wb;
                a.offset_trits < b_end && b.offset_trits < a_end
            }
            (PlaceRoot::IndirectLocal(_), other) | (other, PlaceRoot::IndirectLocal(_)) => {
                !matches!(
                    other,
                    PlaceRoot::Local(lid)
                        if self.temp_locals.contains(&lid) && !self.addr_taken_temps.contains(&lid)
                )
            }
            (PlaceRoot::SretPtr, PlaceRoot::Global(_) | PlaceRoot::IndirectParam(_))
            | (PlaceRoot::Global(_) | PlaceRoot::IndirectParam(_), PlaceRoot::SretPtr) => false,
            (PlaceRoot::IndirectParam(i), PlaceRoot::IndirectParam(j)) => {
                !(self.param_is_var[i] || self.param_is_var[j])
            }
            (PlaceRoot::Global(_), PlaceRoot::IndirectParam(i))
            | (PlaceRoot::IndirectParam(i), PlaceRoot::Global(_)) => !self.param_is_var[i],
            (PlaceRoot::Global(_), PlaceRoot::Global(_)) => false,
            _ => false,
        }
    }

    pub(super) fn can_write_vec_op_directly(&self, dst: Place, inputs: &[Place]) -> bool {
        inputs
            .iter()
            .all(|&inp| inp == dst || !self.places_may_alias(dst, inp))
    }

    pub(super) fn pattern_may_read_place(&self, pat: &TypedPattern, place: Place) -> bool {
        match pat {
            TypedPattern::Predicate { .. } => matches!(
                place.root,
                PlaceRoot::Global(_)
                    | PlaceRoot::IndirectParam(_)
                    | PlaceRoot::IndirectLocal(_)
                    | PlaceRoot::SretPtr
            ),
            TypedPattern::ConstVar { id, is_global, ty } => {
                self.places_may_alias(self.var_place(*id, *is_global, *ty), place)
            }
            TypedPattern::Wildcard
            | TypedPattern::Trit(_)
            | TypedPattern::Bool(_)
            | TypedPattern::Int(_)
            | TypedPattern::EnumVariant { .. } => false,
        }
    }

    pub(super) fn pattern_may_mutate_place(&self, pat: &TypedPattern, place: Place) -> bool {
        match pat {
            TypedPattern::Predicate { .. } => matches!(
                place.root,
                PlaceRoot::Global(_)
                    | PlaceRoot::IndirectParam(_)
                    | PlaceRoot::IndirectLocal(_)
                    | PlaceRoot::SretPtr
            ),
            _ => false,
        }
    }

    pub(super) fn pattern_has_side_effects(pat: &TypedPattern) -> bool {
        matches!(pat, TypedPattern::Predicate { .. })
    }

    pub(super) fn expr_may_read_place(&self, expr: &TypedExpr, place: Place) -> bool {
        if let Some(ep) = self.try_expr_place(expr) {
            return self.places_may_alias(ep, place);
        }
        match &expr.kind {
            TypedExprKind::StringLit(_) => false,
            TypedExprKind::StringOp { op, args } => {
                let reads_heap = matches!(
                    op,
                    StringOp::ByteAt
                        | StringOp::Concat
                        | StringOp::Clone
                        | StringOp::Eq
                        | StringOp::Ne
                ) && matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                );
                reads_heap || args.iter().any(|a| self.expr_may_read_place(a, place))
            }
            TypedExprKind::ListOp { op, args, .. } => {
                let reads_heap = matches!(
                    op,
                    ListOp::Sum | ListOp::Push | ListOp::TryPush | ListOp::Pop | ListOp::Clear
                ) && matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                );
                reads_heap || args.iter().any(|a| self.expr_may_read_place(a, place))
            }
            TypedExprKind::IntConst(_)
            | TypedExprKind::TritConst(_)
            | TypedExprKind::BoolConst(_)
            | TypedExprKind::FloatConst(_)
            | TypedExprKind::NullPtr
            | TypedExprKind::Var { .. } => false,
            TypedExprKind::Try { expr, .. } => self.expr_may_read_place(expr, place),
            TypedExprKind::Move { id } => {
                self.places_may_alias(self.var_place(*id, false, expr.ty), place)
            }
            TypedExprKind::Deref { ptr } => {
                matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) || self.expr_may_read_place(ptr, place)
            }
            TypedExprKind::PtrOf { place: tp } => typed_place_may_alias(self, tp, place),
            TypedExprKind::PtrOffset { ptr, count, .. } => {
                self.expr_may_read_place(ptr, place) || self.expr_may_read_place(count, place)
            }
            TypedExprKind::PtrAddr { ptr } | TypedExprKind::PtrIsNull { ptr } => {
                self.expr_may_read_place(ptr, place)
            }
            TypedExprKind::UnsafeBlock { block, val } => {
                block_may_read_place(self, block, place)
                    || val
                        .as_ref()
                        .is_some_and(|v| self.expr_may_read_place(v, place))
            }
            TypedExprKind::FieldAccess { base, .. }
            | TypedExprKind::VecRepeat { value: base, .. }
            | TypedExprKind::VecSum { vec: base, .. }
            | TypedExprKind::SpreadSlice { source: base, .. }
            | TypedExprKind::SliceLen { slice: base }
            | TypedExprKind::VecLen { vec: base, .. } => self.expr_may_read_place(base, place),
            TypedExprKind::MakeSlice { elems, .. } | TypedExprKind::VecLit { elems, .. } => {
                elems.iter().any(|e| self.expr_may_read_place(e, place))
            }
            TypedExprKind::Index { target, index, .. } => {
                self.expr_may_read_place(target, place) || self.expr_may_read_place(index, place)
            }
            TypedExprKind::SliceIndex {
                slice: target,
                index,
                ..
            }
            | TypedExprKind::ListIndex { target, index, .. } => {
                matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) || self.expr_may_read_place(target, place)
                    || self.expr_may_read_place(index, place)
            }
            TypedExprKind::StructLit { fields, .. } => fields
                .iter()
                .any(|(_, e)| self.expr_may_read_place(e, place)),
            TypedExprKind::EnumConstruct { args, .. } => {
                args.iter().any(|(_, e)| self.expr_may_read_place(e, place))
            }
            TypedExprKind::Cmp3 { lhs, rhs }
            | TypedExprKind::Binary { lhs, rhs, .. }
            | TypedExprKind::VecDot { lhs, rhs, .. }
            | TypedExprKind::VecTDot { lhs, rhs, .. } => {
                self.expr_may_read_place(lhs, place) || self.expr_may_read_place(rhs, place)
            }
            TypedExprKind::VecSelect3 {
                mask,
                neg,
                zero,
                pos,
                ..
            } => {
                self.expr_may_read_place(mask, place)
                    || self.expr_may_read_place(neg, place)
                    || self.expr_may_read_place(zero, place)
                    || self.expr_may_read_place(pos, place)
            }
            TypedExprKind::Unary { expr: inner, .. }
            | TypedExprKind::Cast { expr: inner, .. }
            | TypedExprKind::MakeIfaceView { expr: inner, .. } => {
                self.expr_may_read_place(inner, place)
            }
            TypedExprKind::IfaceCall { receiver, args, .. } => {
                matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) || self.expr_may_read_place(receiver, place)
                    || args.iter().any(|a| self.expr_may_read_place(a, place))
            }
            TypedExprKind::Call { args, .. } => {
                matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) || args.iter().any(|a| self.expr_may_read_place(a, place))
            }
            TypedExprKind::IfExpr {
                cond,
                then_block,
                then_val,
                else_block,
                else_val,
            } => {
                self.expr_may_read_place(cond, place)
                    || block_may_read_place(self, then_block, place)
                    || self.expr_may_read_place(then_val, place)
                    || block_may_read_place(self, else_block, place)
                    || self.expr_may_read_place(else_val, place)
            }
            TypedExprKind::MatchExpr {
                scrutinee, arms, ..
            } => {
                self.expr_may_read_place(scrutinee, place)
                    || arms.iter().any(|a| {
                        self.pattern_may_read_place(&a.pattern, place)
                            || block_may_read_place(self, &a.body, place)
                            || a.result
                                .as_ref()
                                .is_some_and(|r| self.expr_may_read_place(r, place))
                    })
            }
        }
    }

    pub(super) fn place_is_immutable(&self, place: Place) -> bool {
        match place.root {
            PlaceRoot::Global(idx) => !self.global_is_var[idx],
            PlaceRoot::Local(lid) => !self.local_is_var.get(&lid).copied().unwrap_or(false),
            PlaceRoot::Param(_) => true,
            // IndirectParam / IndirectLocal / SretPtr might alias a mutable global or var caller slot.
            PlaceRoot::IndirectParam(_)
            | PlaceRoot::IndirectLocal(_)
            | PlaceRoot::SretPtr
            | PlaceRoot::ReturnSlot => false,
        }
    }

    pub(super) fn argument_may_mutate_place(
        &self,
        arg: &TypedExpr,
        is_var: bool,
        place: Place,
    ) -> bool {
        (is_var
            && self
                .try_expr_place(arg)
                .is_none_or(|p| self.places_may_alias(p, place)))
            || self.expr_may_mutate_place(arg, place)
    }

    pub(super) fn expr_may_mutate_place(&self, expr: &TypedExpr, place: Place) -> bool {
        if self.place_is_immutable(place) {
            return false;
        }
        match &expr.kind {
            TypedExprKind::StringLit(_) => false,
            TypedExprKind::StringOp { args, .. } => {
                args.iter().any(|a| self.expr_may_mutate_place(a, place))
            }
            TypedExprKind::ListOp { op, args, .. } => {
                let mutates_heap_or_list = matches!(
                    op,
                    ListOp::Push | ListOp::TryPush | ListOp::Pop | ListOp::Clear
                ) && (matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) || self
                    .try_expr_place(&args[0])
                    .is_none_or(|ap| self.places_may_alias(ap, place)));
                mutates_heap_or_list || args.iter().any(|a| self.expr_may_mutate_place(a, place))
            }
            TypedExprKind::IntConst(_)
            | TypedExprKind::TritConst(_)
            | TypedExprKind::BoolConst(_)
            | TypedExprKind::FloatConst(_)
            | TypedExprKind::NullPtr
            | TypedExprKind::Var { .. }
            | TypedExprKind::Move { .. } => false,
            TypedExprKind::Try { .. } => true,
            TypedExprKind::PtrOf { .. } => false,
            TypedExprKind::Deref { ptr }
            | TypedExprKind::PtrAddr { ptr }
            | TypedExprKind::PtrIsNull { ptr } => self.expr_may_mutate_place(ptr, place),
            TypedExprKind::PtrOffset { ptr, count, .. } => {
                self.expr_may_mutate_place(ptr, place) || self.expr_may_mutate_place(count, place)
            }
            TypedExprKind::UnsafeBlock { block, val } => {
                block_may_mutate_place(self, block, place)
                    || val
                        .as_ref()
                        .is_some_and(|v| self.expr_may_mutate_place(v, place))
            }
            TypedExprKind::FieldAccess { base: inner, .. }
            | TypedExprKind::Unary { expr: inner, .. }
            | TypedExprKind::Cast { expr: inner, .. }
            | TypedExprKind::MakeIfaceView { expr: inner, .. }
            | TypedExprKind::VecRepeat { value: inner, .. }
            | TypedExprKind::VecSum { vec: inner, .. }
            | TypedExprKind::SpreadSlice { source: inner, .. }
            | TypedExprKind::SliceLen { slice: inner }
            | TypedExprKind::VecLen { vec: inner, .. } => self.expr_may_mutate_place(inner, place),
            TypedExprKind::MakeSlice { elems, .. } | TypedExprKind::VecLit { elems, .. } => {
                elems.iter().any(|e| self.expr_may_mutate_place(e, place))
            }
            TypedExprKind::Index { target, index, .. }
            | TypedExprKind::SliceIndex {
                slice: target,
                index,
                ..
            }
            | TypedExprKind::ListIndex { target, index, .. } => {
                self.expr_may_mutate_place(target, place)
                    || self.expr_may_mutate_place(index, place)
            }
            TypedExprKind::StructLit { fields, .. } => fields
                .iter()
                .any(|(_, e)| self.expr_may_mutate_place(e, place)),
            TypedExprKind::EnumConstruct { args, .. } => args
                .iter()
                .any(|(_, e)| self.expr_may_mutate_place(e, place)),
            TypedExprKind::Cmp3 { lhs, rhs }
            | TypedExprKind::Binary { lhs, rhs, .. }
            | TypedExprKind::VecDot { lhs, rhs, .. }
            | TypedExprKind::VecTDot { lhs, rhs, .. } => {
                self.expr_may_mutate_place(lhs, place) || self.expr_may_mutate_place(rhs, place)
            }
            TypedExprKind::VecSelect3 {
                mask,
                neg,
                zero,
                pos,
                ..
            } => {
                self.expr_may_mutate_place(mask, place)
                    || self.expr_may_mutate_place(neg, place)
                    || self.expr_may_mutate_place(zero, place)
                    || self.expr_may_mutate_place(pos, place)
            }
            TypedExprKind::Call { func, args } => {
                if matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) {
                    return true;
                }
                let callee_params = &self.func_ios[func.0].params;
                args.iter().zip(callee_params).any(|(arg, (_, is_var, _))| {
                    self.argument_may_mutate_place(arg, *is_var, place)
                })
            }
            TypedExprKind::IfaceCall {
                receiver,
                iface_id,
                method_idx,
                args,
            } => {
                if matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) {
                    return true;
                }
                let params = &self.types.ifaces[iface_id.0].methods[*method_idx].params;
                self.expr_may_mutate_place(receiver, place)
                    || args.iter().zip(params).any(|(arg, (mode, _))| {
                        self.argument_may_mutate_place(
                            arg,
                            *mode == crate::ast::ParamMode::Var,
                            place,
                        )
                    })
            }
            TypedExprKind::IfExpr {
                cond,
                then_block,
                then_val,
                else_block,
                else_val,
            } => {
                self.expr_may_mutate_place(cond, place)
                    || block_may_mutate_place(self, then_block, place)
                    || self.expr_may_mutate_place(then_val, place)
                    || block_may_mutate_place(self, else_block, place)
                    || self.expr_may_mutate_place(else_val, place)
            }
            TypedExprKind::MatchExpr {
                scrutinee, arms, ..
            } => {
                self.expr_may_mutate_place(scrutinee, place)
                    || arms.iter().any(|a| {
                        self.pattern_may_mutate_place(&a.pattern, place)
                            || block_may_mutate_place(self, &a.body, place)
                            || a.result
                                .as_ref()
                                .is_some_and(|r| self.expr_may_mutate_place(r, place))
                    })
            }
        }
    }

    pub(super) fn expr_has_control_or_side_effects(&self, expr: &TypedExpr) -> bool {
        if self.types.needs_drop(expr.ty) {
            return true;
        }
        match &expr.kind {
            TypedExprKind::StringLit(_) => false,
            TypedExprKind::StringOp { .. }
            | TypedExprKind::ListOp { .. }
            | TypedExprKind::SliceIndex { .. }
            | TypedExprKind::ListIndex { .. } => true,
            TypedExprKind::IntConst(_)
            | TypedExprKind::TritConst(_)
            | TypedExprKind::BoolConst(_)
            | TypedExprKind::FloatConst(_)
            | TypedExprKind::NullPtr
            | TypedExprKind::Var { .. }
            | TypedExprKind::Move { .. } => false,
            TypedExprKind::Deref { .. } => true,
            TypedExprKind::Try { .. } => true,
            TypedExprKind::PtrOf { .. } => false,
            TypedExprKind::PtrOffset { ptr, count, .. } => {
                self.expr_has_control_or_side_effects(ptr)
                    || self.expr_has_control_or_side_effects(count)
            }
            TypedExprKind::PtrAddr { ptr } | TypedExprKind::PtrIsNull { ptr } => {
                self.expr_has_control_or_side_effects(ptr)
            }
            TypedExprKind::UnsafeBlock { block, val } => {
                block_has_control_or_side_effects(self, block)
                    || val
                        .as_ref()
                        .is_some_and(|v| self.expr_has_control_or_side_effects(v))
            }
            TypedExprKind::FieldAccess { base, .. }
            | TypedExprKind::Unary { expr: base, .. }
            | TypedExprKind::MakeIfaceView { expr: base, .. }
            | TypedExprKind::VecRepeat { value: base, .. }
            | TypedExprKind::VecSum { vec: base, .. }
            | TypedExprKind::SpreadSlice { source: base, .. }
            | TypedExprKind::SliceLen { slice: base }
            | TypedExprKind::VecLen { vec: base, .. } => {
                self.expr_has_control_or_side_effects(base)
            }
            TypedExprKind::Cast {
                expr: base,
                from_ty,
                ..
            } => {
                (from_ty.is_float() && expr.ty.is_int())
                    || self.expr_has_control_or_side_effects(base)
            }
            TypedExprKind::MakeSlice { elems, .. } | TypedExprKind::VecLit { elems, .. } => elems
                .iter()
                .any(|e| self.expr_has_control_or_side_effects(e)),
            TypedExprKind::Index {
                target,
                index,
                const_index,
                ..
            } => {
                const_index.is_none()
                    || self.expr_has_control_or_side_effects(target)
                    || self.expr_has_control_or_side_effects(index)
            }
            TypedExprKind::StructLit { fields, .. } => fields
                .iter()
                .any(|(_, e)| self.expr_has_control_or_side_effects(e)),
            TypedExprKind::EnumConstruct { args, .. } => args
                .iter()
                .any(|(_, e)| self.expr_has_control_or_side_effects(e)),
            TypedExprKind::Cmp3 { lhs, rhs }
            | TypedExprKind::VecDot { lhs, rhs, .. }
            | TypedExprKind::VecTDot { lhs, rhs, .. } => {
                self.expr_has_control_or_side_effects(lhs)
                    || self.expr_has_control_or_side_effects(rhs)
            }
            TypedExprKind::Binary { op, lhs, rhs } => {
                let is_int_div_mod = matches!(op, BinaryOp::Div | BinaryOp::Mod)
                    && (lhs.ty.is_int()
                        || matches!(lhs.ty, Type::Vec(vid) if self.types.vec_def(vid).elem.is_int()));
                is_int_div_mod
                    || self.expr_has_control_or_side_effects(lhs)
                    || self.expr_has_control_or_side_effects(rhs)
            }
            TypedExprKind::VecSelect3 {
                mask,
                neg,
                zero,
                pos,
                ..
            } => {
                self.expr_has_control_or_side_effects(mask)
                    || self.expr_has_control_or_side_effects(neg)
                    || self.expr_has_control_or_side_effects(zero)
                    || self.expr_has_control_or_side_effects(pos)
            }
            TypedExprKind::Call { .. } | TypedExprKind::IfaceCall { .. } => true,
            TypedExprKind::IfExpr {
                cond,
                then_block,
                then_val,
                else_block,
                else_val,
            } => {
                self.expr_has_control_or_side_effects(cond)
                    || block_has_control_or_side_effects(self, then_block)
                    || self.expr_has_control_or_side_effects(then_val)
                    || block_has_control_or_side_effects(self, else_block)
                    || self.expr_has_control_or_side_effects(else_val)
            }
            TypedExprKind::MatchExpr {
                scrutinee, arms, ..
            } => {
                self.expr_has_control_or_side_effects(scrutinee)
                    || arms.iter().any(|a| {
                        Self::pattern_has_side_effects(&a.pattern)
                            || block_has_control_or_side_effects(self, &a.body)
                            || a.result
                                .as_ref()
                                .is_some_and(|r| self.expr_has_control_or_side_effects(r))
                    })
            }
        }
    }
}

pub(super) fn block_may_read_place(ctx: &LowerCtx<'_>, block: &TypedBlock, place: Place) -> bool {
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

pub(super) fn typed_place_may_alias(ctx: &LowerCtx<'_>, target: &TypedPlace, place: Place) -> bool {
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

pub(super) fn block_may_mutate_place(ctx: &LowerCtx<'_>, block: &TypedBlock, place: Place) -> bool {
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

pub(super) fn block_has_control_or_side_effects(ctx: &LowerCtx<'_>, block: &TypedBlock) -> bool {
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

/// Computes backward liveness & interference across CFG blocks for dead compiler temp slots,
/// packing non-interfering temp slots into overlapping stack offsets.
pub(super) fn pack_temp_slots(
    func: &mut MirFunc,
    types: &TypeRegistry,
    temp_locals: &HashSet<LocalId>,
    addr_taken_temps: &HashSet<LocalId>,
) {
    let n_locals = func.locals.len();
    let mut reusable = vec![false; n_locals];
    let mut fixed_locals_trits = 0i64;
    let mut packable_ids = Vec::new();

    for local in &mut func.locals {
        let w = i64::from(types.width_trits(local.ty));
        let is_reusable =
            w > 0 && temp_locals.contains(&local.id) && !addr_taken_temps.contains(&local.id);
        if is_reusable {
            reusable[local.id.0] = true;
            packable_ids.push((w, local.id));
        } else {
            fixed_locals_trits += w;
            local.fp_neg_offset = fixed_locals_trits;
        }
    }

    if packable_ids.is_empty() {
        func.locals_trits = fixed_locals_trits;
        return;
    }

    let add_read = |p: Place, uses: &mut Vec<usize>| match p.root {
        PlaceRoot::Local(lid) | PlaceRoot::IndirectLocal(lid) if reusable[lid.0] => {
            uses.push(lid.0);
        }
        _ => {}
    };
    let add_write =
        |dst: Place, force_partial: bool, uses: &mut Vec<usize>, defs: &mut Vec<usize>| {
            if let PlaceRoot::IndirectLocal(lid) = dst.root {
                if reusable[lid.0] {
                    uses.push(lid.0);
                }
                return;
            }
            if let PlaceRoot::Local(lid) = dst.root {
                if reusable[lid.0] {
                    let full_w = types.width_trits(func.locals[lid.0].ty);
                    let dst_w = types.width_trits(dst.ty);
                    let is_full =
                        !force_partial && dst.offset_trits == 0 && dst_w == full_w && dst_w > 0;
                    defs.push(lid.0);
                    if !is_full {
                        uses.push(lid.0);
                    }
                }
            }
        };

    let collect_stmt_io = |stmt: &MirStmt| -> (Vec<usize>, Vec<usize>) {
        let mut uses = Vec::new();
        let mut defs = Vec::new();

        match stmt {
            MirStmt::LifetimeStart(lid) => {
                if reusable[lid.0] {
                    defs.push(lid.0);
                }
            }
            MirStmt::SourceLine(_) => {}
            MirStmt::AddrOf { dst, src } => {
                add_read(*src, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::PtrOffset {
                dst, ptr, count, ..
            } => {
                add_read(*ptr, &mut uses);
                add_read(*count, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::AsmBlock { touched_places, .. } => {
                for &p in touched_places {
                    add_read(p, &mut uses);
                    add_write(p, true, &mut uses, &mut defs);
                }
            }
            MirStmt::BoundsCheck { index, .. } => add_read(*index, &mut uses),
            MirStmt::DynamicBoundsCheck { index, len } => {
                add_read(*index, &mut uses);
                add_read(*len, &mut uses);
            }
            MirStmt::CopyDynamic {
                dst_addr,
                src_addr,
                len_trits,
            } => {
                for p in [dst_addr, src_addr, len_trits] {
                    add_read(*p, &mut uses);
                }
            }
            MirStmt::SysMemMap {
                sys_buf,
                dst_addr,
                dst_status,
                len_trits,
            } => {
                add_read(*len_trits, &mut uses);
                for p in [sys_buf, dst_addr, dst_status] {
                    add_write(*p, false, &mut uses, &mut defs);
                }
            }
            MirStmt::SysMemUnmap {
                sys_buf,
                addr,
                len_trits,
            } => {
                add_read(*addr, &mut uses);
                add_read(*len_trits, &mut uses);
                add_write(*sys_buf, false, &mut uses, &mut defs);
            }
            MirStmt::ConstString { dst, .. } | MirStmt::VtableAddr { dst, .. } => {
                add_write(*dst, false, &mut uses, &mut defs)
            }
            MirStmt::DynamicIndexAddr {
                dst_ptr,
                data_addr,
                index,
                ..
            } => {
                add_read(*data_addr, &mut uses);
                add_read(*index, &mut uses);
                add_write(*dst_ptr, false, &mut uses, &mut defs);
            }
            MirStmt::IndexAddr {
                dst_ptr,
                base,
                index,
                ..
            } => {
                add_read(*base, &mut uses);
                add_read(*index, &mut uses);
                add_write(*dst_ptr, false, &mut uses, &mut defs);
            }
            MirStmt::ConstInt { dst, .. }
            | MirStmt::ConstTrit { dst, .. }
            | MirStmt::ConstBool { dst, .. }
            | MirStmt::ConstFloat { dst, .. }
            | MirStmt::VecFillConstInt { dst, .. }
            | MirStmt::VecFillConstTrit { dst, .. }
            | MirStmt::VecFillConstBool { dst, .. } => add_write(*dst, false, &mut uses, &mut defs),
            MirStmt::ZeroRange { dst, .. } => add_write(*dst, true, &mut uses, &mut defs),
            MirStmt::Copy { dst, src }
            | MirStmt::WidenInt { dst, src }
            | MirStmt::NarrowInt { dst, src }
            | MirStmt::IntToFloat { dst, src }
            | MirStmt::FloatToInt { dst, src }
            | MirStmt::FloatCvt { dst, src }
            | MirStmt::BoolToTrit { dst, src }
            | MirStmt::Unary { dst, src, .. }
            | MirStmt::VecRepeatCopy { dst, elem: src, .. }
            | MirStmt::VecUnary { dst, src, .. }
            | MirStmt::VecSum { dst, src, .. } => {
                add_read(*src, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::ListSum {
                dst,
                data_addr,
                len,
                ..
            } => {
                add_read(*data_addr, &mut uses);
                add_read(*len, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::Cmp3 { dst, lhs, rhs }
            | MirStmt::Binary { dst, lhs, rhs, .. }
            | MirStmt::VecBinary { dst, lhs, rhs, .. }
            | MirStmt::VecDot { dst, lhs, rhs, .. } => {
                add_read(*lhs, &mut uses);
                add_read(*rhs, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::VecTDot {
                dst,
                int_vec,
                trit_vec,
                ..
            } => {
                add_read(*int_vec, &mut uses);
                add_read(*trit_vec, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::VecSelect3 {
                dst,
                mask,
                neg,
                zero,
                pos,
                ..
            } => {
                add_read(*mask, &mut uses);
                add_read(*neg, &mut uses);
                add_read(*zero, &mut uses);
                add_read(*pos, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::IfaceCall {
                dst,
                receiver,
                args,
                ..
            } => {
                add_read(*receiver, &mut uses);
                for a in args {
                    match a {
                        CallArg::ByValue(p) | CallArg::ByAddr(p) => add_read(*p, &mut uses),
                    }
                }
                if let Some(d) = dst {
                    add_write(*d, false, &mut uses, &mut defs);
                }
            }
            MirStmt::Call { dst, args, .. } => {
                for a in args {
                    match a {
                        CallArg::ByValue(p) | CallArg::ByAddr(p) => add_read(*p, &mut uses),
                    }
                }
                if let Some(d) = dst {
                    add_write(*d, false, &mut uses, &mut defs);
                }
            }
        }
        (uses, defs)
    };

    let collect_term_uses = |term: &MirTerm| -> Vec<usize> {
        let mut uses = Vec::new();
        let mut add = |p: Place| match p.root {
            PlaceRoot::Local(lid) | PlaceRoot::IndirectLocal(lid) if reusable[lid.0] => {
                uses.push(lid.0);
            }
            _ => {}
        };
        match term {
            MirTerm::BranchBool { cond, .. } => add(*cond),
            MirTerm::BranchTrit { scrutinee, .. } => add(*scrutinee),
            MirTerm::BranchCmp { lhs, rhs, .. } => {
                add(*lhs);
                add(*rhs);
            }
            MirTerm::BranchSign { src, .. } => add(*src),
            MirTerm::Goto(_) | MirTerm::Return => {}
        }
        uses
    };

    let n_blocks = func.blocks.len();
    let mut live_in: Vec<HashSet<usize>> = vec![HashSet::new(); n_blocks];
    let mut live_out: Vec<HashSet<usize>> = vec![HashSet::new(); n_blocks];

    loop {
        let mut changed = false;
        for b in (0..n_blocks).rev() {
            let mut out_set = HashSet::new();
            match &func.blocks[b].term {
                MirTerm::Goto(s) => out_set.extend(&live_in[s.0]),
                MirTerm::BranchBool {
                    true_bb, false_bb, ..
                } => {
                    out_set.extend(&live_in[true_bb.0]);
                    out_set.extend(&live_in[false_bb.0]);
                }
                MirTerm::BranchTrit {
                    neg_bb,
                    zero_bb,
                    pos_bb,
                    ..
                } => {
                    out_set.extend(&live_in[neg_bb.0]);
                    out_set.extend(&live_in[zero_bb.0]);
                    out_set.extend(&live_in[pos_bb.0]);
                }
                MirTerm::BranchCmp {
                    lt_bb,
                    eq_bb,
                    gt_bb,
                    ..
                }
                | MirTerm::BranchSign {
                    lt_bb,
                    eq_bb,
                    gt_bb,
                    ..
                } => {
                    out_set.extend(&live_in[lt_bb.0]);
                    out_set.extend(&live_in[eq_bb.0]);
                    out_set.extend(&live_in[gt_bb.0]);
                }
                MirTerm::Return => {}
            }

            let mut cur = out_set.clone();
            for u in collect_term_uses(&func.blocks[b].term) {
                cur.insert(u);
            }
            for stmt in func.blocks[b].stmts.iter().rev() {
                let (uses, defs) = collect_stmt_io(stmt);
                for d in defs {
                    cur.remove(&d);
                }
                for u in uses {
                    cur.insert(u);
                }
            }

            if cur != live_in[b] || out_set != live_out[b] {
                live_in[b] = cur;
                live_out[b] = out_set;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut interfere: Vec<HashSet<usize>> = vec![HashSet::new(); n_locals];
    let add_pair = |interfere: &mut [HashSet<usize>], a: usize, b: usize| {
        if a != b {
            interfere[a].insert(b);
            interfere[b].insert(a);
        }
    };
    let add_clique = |interfere: &mut [HashSet<usize>], set: &HashSet<usize>| {
        let items: Vec<usize> = set.iter().copied().collect();
        for i in 0..items.len() {
            for j in (i + 1)..items.len() {
                add_pair(interfere, items[i], items[j]);
            }
        }
    };

    for b in 0..n_blocks {
        let mut live = live_out[b].clone();
        add_clique(&mut interfere, &live);
        for u in collect_term_uses(&func.blocks[b].term) {
            live.insert(u);
        }
        add_clique(&mut interfere, &live);

        for stmt in func.blocks[b].stmts.iter().rev() {
            let (uses, defs) = collect_stmt_io(stmt);
            for i in 0..defs.len() {
                let d = defs[i];
                for &x in &live {
                    add_pair(&mut interfere, d, x);
                }
                for &u in &uses {
                    add_pair(&mut interfere, d, u);
                }
                for &d2 in &defs[(i + 1)..] {
                    add_pair(&mut interfere, d, d2);
                }
            }
            for d in defs {
                live.remove(&d);
            }
            for u in uses {
                live.insert(u);
            }
            add_clique(&mut interfere, &live);
        }
    }

    // Place wider temp slots first, breaking ties by LocalId for determinism.
    packable_ids.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1 .0.cmp(&b.1 .0)));
    let mut placed: Vec<(usize, i64, i64)> = Vec::with_capacity(packable_ids.len());
    let mut max_temp_end = 0i64;

    for (w, lid) in packable_ids {
        let mut forbidden: Vec<(i64, i64)> = placed
            .iter()
            .filter(|(other_id, _, _)| interfere[lid.0].contains(other_id))
            .map(|&(_, s, e)| (s, e))
            .collect();
        forbidden.sort_unstable();

        let mut start = 0i64;
        for (fs, fe) in forbidden {
            if start + w <= fs {
                break;
            }
            if start < fe {
                start = fe;
            }
        }
        let end = start + w;
        placed.push((lid.0, start, end));
        func.locals[lid.0].fp_neg_offset = fixed_locals_trits + end;
        max_temp_end = max_temp_end.max(end);
    }

    func.locals_trits = fixed_locals_trits + max_temp_end;
}
