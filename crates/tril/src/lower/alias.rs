//! Submodule extracted from parent module.

use super::*;

mod blocks;
mod pack;

pub(super) use blocks::*;
pub(super) use pack::pack_temp_slots;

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
                        | StringOp::Cmp
                        | StringOp::Hash
                ) && matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                );
                reads_heap || args.iter().any(|a| self.expr_may_read_place(a, place))
            }
            TypedExprKind::RangeOp { args, .. } => {
                args.iter().any(|a| self.expr_may_read_place(a, place))
            }
            TypedExprKind::ListOp { op, args, .. } => {
                let reads_heap = matches!(
                    op,
                    ListOp::Sum
                        | ListOp::Push
                        | ListOp::TryPush
                        | ListOp::Pop
                        | ListOp::Clear
                        | ListOp::Insert
                        | ListOp::Remove
                        | ListOp::Swap
                        | ListOp::Reserve
                        | ListOp::Clone
                        | ListOp::ExtendMove
                        | ListOp::ExtendCopy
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
            | TypedExprKind::RawHash(inner)
            | TypedExprKind::Cast { expr: inner, .. }
            | TypedExprKind::MakeIfaceView { expr: inner, .. } => {
                self.expr_may_read_place(inner, place)
            }
            TypedExprKind::MakeClosure { env, .. } => env
                .as_ref()
                .is_some_and(|e| self.expr_may_read_place(e, place)),
            TypedExprKind::ClosureCall { .. } => true,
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
            TypedExprKind::Panic { msg, .. } => self.expr_may_read_place(msg, place),
            TypedExprKind::Assert { cond, fail_msg, .. } => {
                self.expr_may_read_place(cond, place) || self.expr_may_read_place(fail_msg, place)
            }
            TypedExprKind::AssertEq(spec) => {
                matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) || self.expr_may_read_place(&spec.lhs, place)
                    || self.expr_may_read_place(&spec.rhs, place)
                    || spec
                        .msg
                        .as_ref()
                        .is_some_and(|m| self.expr_may_read_place(m, place))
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
            TypedExprKind::StringOp { args, .. } | TypedExprKind::RangeOp { args, .. } => {
                args.iter().any(|a| self.expr_may_mutate_place(a, place))
            }
            TypedExprKind::ListOp { op, args, .. } => {
                let mutates_heap_or_list = matches!(
                    op,
                    ListOp::Push
                        | ListOp::TryPush
                        | ListOp::Pop
                        | ListOp::Clear
                        | ListOp::Insert
                        | ListOp::Remove
                        | ListOp::Swap
                        | ListOp::Reserve
                        | ListOp::ExtendMove
                        | ListOp::ExtendCopy
                ) && (matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) || self
                    .try_expr_place(&args[0])
                    .is_none_or(|ap| self.places_may_alias(ap, place))
                    || (*op == ListOp::ExtendMove
                        && self
                            .try_expr_place(&args[1])
                            .is_none_or(|ap| self.places_may_alias(ap, place))));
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
            | TypedExprKind::RawHash(inner)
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
            TypedExprKind::Panic { .. }
            | TypedExprKind::Assert { .. }
            | TypedExprKind::AssertEq(_) => true,
            TypedExprKind::MakeClosure { env, .. } => env
                .as_ref()
                .is_some_and(|e| self.expr_may_mutate_place(e, place)),
            TypedExprKind::ClosureCall { .. } => true,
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
            TypedExprKind::RangeOp { args, .. } => args
                .iter()
                .any(|a| self.expr_has_control_or_side_effects(a)),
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
            | TypedExprKind::RawHash(base)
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
            TypedExprKind::Panic { .. }
            | TypedExprKind::Assert { .. }
            | TypedExprKind::AssertEq(_) => true,
            TypedExprKind::MakeClosure { env, .. } => env
                .as_ref()
                .is_some_and(|e| self.expr_has_control_or_side_effects(e)),
            TypedExprKind::Call { .. }
            | TypedExprKind::IfaceCall { .. }
            | TypedExprKind::ClosureCall { .. } => true,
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
