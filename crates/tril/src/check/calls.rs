//! Submodule extracted from check.rs.

use super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(super) fn is_untyped_literal(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::IntLit(_) | ExprKind::FloatLit(_) | ExprKind::NullLit => true,
            ExprKind::TritLit {
                single_trit: false, ..
            } => true,
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: inner,
            } => matches!(inner.kind, ExprKind::IntLit(_) | ExprKind::FloatLit(_)),
            _ => false,
        }
    }

    pub(super) fn needs_type_hint(expr: &Expr) -> bool {
        Self::is_untyped_literal(expr)
            || matches!(&expr.kind, ExprKind::VecLit(_) | ExprKind::VecRepeat { .. })
    }

    pub(super) fn check_mutable_lvalue_arg(
        &mut self,
        expr: &Expr,
    ) -> Result<(Option<PlacePath>, TypedExpr), CompileError> {
        let mut ast_steps: Vec<AssignStep> = Vec::new();
        let mut cur = expr;
        let base_root = loop {
            let cur_span = cur.span;
            match &cur.kind {
                ExprKind::Ident(base) => break AssignRoot::Ident(base.clone()),
                ExprKind::Unary {
                    op: UnaryOp::Deref,
                    expr: ptr,
                } => break AssignRoot::Deref(ptr.clone()),
                ExprKind::MemberAccess { target, member } => {
                    ast_steps.push(AssignStep::Field(member.clone(), cur_span));
                    cur = target;
                }
                ExprKind::Index { target, index } => {
                    ast_steps.push(AssignStep::Index((**index).clone(), cur_span));
                    cur = target;
                }
                _ => {
                    return Err(CompileError::new(
                        expr.span,
                        "`var` argument must be an addressable mutable variable, field, or vector element",
                    ));
                }
            }
        };
        ast_steps.reverse();
        let target = AssignTarget {
            root: base_root,
            steps: ast_steps,
            span: expr.span,
        };
        let (place, path_opt, is_fully_var, can_mutate_interior, label_name) =
            self.resolve_assign_place(&target)?;
        if let Some(ref p) = path_opt {
            self.check_exclusive_borrow(p, expr.span, "mutably borrow")?;
        }
        let mut typed = match &place.root {
            TypedPlaceRoot::Var { id, is_global } => {
                if !*is_global && !self.init.must_live.contains(id) {
                    return Err(CompileError::new(
                        expr.span,
                        format!("variable '{label_name}' used before initialization or after move"),
                    ));
                }
                let base_ty = if *is_global {
                    self.checker.globals[id.0].ty
                } else {
                    self.locals[id.0].ty
                };
                TypedExpr {
                    kind: TypedExprKind::Var {
                        id: *id,
                        is_global: *is_global,
                    },
                    ty: base_ty,
                    span: expr.span,
                }
            }
            TypedPlaceRoot::Deref(ptr_typed) => {
                let Type::Ptr(pid) = ptr_typed.ty else {
                    unreachable!("checked ptr deref")
                };
                let elem_ty = self.checker.types.ptrs[pid.0].elem;
                TypedExpr {
                    kind: TypedExprKind::Deref {
                        ptr: ptr_typed.clone(),
                    },
                    ty: elem_ty,
                    span: expr.span,
                }
            }
        };
        let allowed = if place.steps.is_empty() {
            is_fully_var
        } else {
            can_mutate_interior
        };
        if !allowed {
            return Err(CompileError::new(
                expr.span,
                "cannot pass immutable `val` variable or field to `var` parameter",
            ));
        }

        let dummy_steps: Vec<PathStep> =
            path_opt
                .as_ref()
                .map(|p| p.steps.clone())
                .unwrap_or_else(|| {
                    place
                        .steps
                        .iter()
                        .enumerate()
                        .map(|(i, s)| match s {
                            TypedPlaceStep::StaticOffset(_) => PathStep::Field(i),
                            TypedPlaceStep::DynamicIndex { .. }
                            | TypedPlaceStep::ListDynamicIndex { .. } => PathStep::DynIndex,
                        })
                        .collect()
                });
        for (step, _ps) in place.steps.iter().zip(dummy_steps) {
            match step {
                TypedPlaceStep::StaticOffset(off) => {
                    if let Type::Struct(sid) = typed.ty {
                        let (fidx, fdef) = self.checker.types.structs[sid.0]
                            .fields
                            .iter()
                            .enumerate()
                            .find(|(_, f)| f.offset_trits == *off)
                            .expect("checked struct field offset");
                        typed = TypedExpr {
                            kind: TypedExprKind::FieldAccess {
                                base: Box::new(typed),
                                field_idx: fidx,
                                offset_trits: *off,
                            },
                            ty: fdef.ty,
                            span: expr.span,
                        };
                    } else if let Type::Vec(vid) = typed.ty {
                        let vdef = self.checker.types.vecs[vid.0].clone();
                        let k = *off / vdef.elem_width_trits.max(1);
                        typed = TypedExpr {
                            kind: TypedExprKind::Index {
                                target: Box::new(typed),
                                index: Box::new(TypedExpr {
                                    kind: TypedExprKind::IntConst(i64::from(k)),
                                    ty: Type::I27,
                                    span: expr.span,
                                }),
                                len: vdef.len,
                                elem_width_trits: vdef.elem_width_trits,
                                const_index: Some(k),
                            },
                            ty: vdef.elem,
                            span: expr.span,
                        };
                    }
                }
                TypedPlaceStep::DynamicIndex {
                    index,
                    len,
                    elem_width_trits,
                } => {
                    let Type::Vec(vid) = typed.ty else {
                        unreachable!("checked vec dyn index step")
                    };
                    let elem_ty = self.checker.types.vecs[vid.0].elem;
                    typed = TypedExpr {
                        kind: TypedExprKind::Index {
                            target: Box::new(typed),
                            index: index.clone(),
                            len: *len,
                            elem_width_trits: *elem_width_trits,
                            const_index: None,
                        },
                        ty: elem_ty,
                        span: expr.span,
                    };
                }
                TypedPlaceStep::ListDynamicIndex {
                    index,
                    elem_width_trits,
                } => {
                    let Type::List(lid) = typed.ty else {
                        unreachable!("checked list dyn index step")
                    };
                    let elem_ty = self.checker.types.lists[lid.0].elem;
                    typed = TypedExpr {
                        kind: TypedExprKind::ListIndex {
                            target: Box::new(typed),
                            index: index.clone(),
                            elem_width_trits: *elem_width_trits,
                        },
                        ty: elem_ty,
                        span: expr.span,
                    };
                }
            }
        }
        Ok((path_opt, typed))
    }

    pub(super) fn extract_path_from_typed_expr(&self, expr: &TypedExpr) -> Option<PlacePath> {
        let mut steps = Vec::new();
        let mut cur = expr;
        loop {
            match &cur.kind {
                TypedExprKind::Var { id, is_global } => {
                    steps.reverse();
                    return Some(PlacePath {
                        root: (*id, *is_global),
                        steps,
                    });
                }
                TypedExprKind::FieldAccess {
                    base, field_idx, ..
                } => {
                    steps.push(PathStep::Field(*field_idx));
                    cur = base;
                }
                TypedExprKind::Index {
                    target,
                    const_index,
                    ..
                } => {
                    if let Some(k) = const_index {
                        steps.push(PathStep::ConstIndex(*k));
                    } else {
                        steps.push(PathStep::DynIndex);
                    }
                    cur = target;
                }
                TypedExprKind::SliceIndex { slice: target, .. }
                | TypedExprKind::ListIndex { target, .. } => {
                    steps.push(PathStep::DynIndex);
                    cur = target;
                }
                _ => return None,
            }
        }
    }

    pub(super) fn is_slice_element(expr: &TypedExpr) -> bool {
        match &expr.kind {
            TypedExprKind::SliceIndex { .. } => true,
            TypedExprKind::FieldAccess { base, .. }
            | TypedExprKind::ListIndex { target: base, .. }
            | TypedExprKind::Index { target: base, .. } => Self::is_slice_element(base),
            _ => false,
        }
    }

    pub(super) fn validate_mutable_lvalue_from_typed(
        &self,
        expr: &TypedExpr,
    ) -> Result<Option<PlacePath>, CompileError> {
        let mut steps = Vec::new();
        let mut cur = expr;
        loop {
            match &cur.kind {
                TypedExprKind::Var { id, is_global } => {
                    if !self.root_allows_interior_mut(*id, *is_global) {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot pass immutable `val` variable or field to `var` parameter",
                        ));
                    }
                    steps.reverse();
                    let path = PlacePath {
                        root: (*id, *is_global),
                        steps,
                    };
                    self.check_exclusive_borrow(&path, expr.span, "mutably borrow")?;
                    return Ok(Some(path));
                }
                TypedExprKind::Deref { ptr } => {
                    let Type::Ptr(pid) = ptr.ty else {
                        unreachable!();
                    };
                    let pdef = self.checker.types.ptr_def(pid);
                    if !pdef.is_var || pdef.nullable {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot pass non-`var` or nullable pointer dereference to `var` parameter",
                        ));
                    }
                    return Ok(None);
                }
                TypedExprKind::FieldAccess {
                    base, field_idx, ..
                } => {
                    let Type::Struct(sid) = base.ty else {
                        return Err(CompileError::new(
                            expr.span,
                            "`var` argument must be an addressable mutable variable, field, or vector element",
                        ));
                    };
                    let fdef = &self.checker.types.structs[sid.0].fields[*field_idx];
                    if !fdef.is_var {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot pass immutable `val` variable or field to `var` parameter",
                        ));
                    }
                    steps.push(PathStep::Field(*field_idx));
                    cur = base;
                }
                TypedExprKind::Index {
                    target,
                    const_index,
                    ..
                } => {
                    if let Some(k) = const_index {
                        steps.push(PathStep::ConstIndex(*k));
                    } else {
                        steps.push(PathStep::DynIndex);
                    }
                    cur = target;
                }
                TypedExprKind::ListIndex { target, .. } => {
                    steps.push(PathStep::DynIndex);
                    cur = target;
                }
                _ => {
                    return Err(CompileError::new(
                        expr.span,
                        "`var` argument must be an addressable mutable variable, field, or vector element",
                    ));
                }
            }
        }
    }

    #[inline(never)]
    pub(super) fn check_call_with_args(
        &mut self,
        sig: &FuncSig,
        display_name: &str,
        arg_exprs: &[&Expr],
        prechecked_first: Option<TypedExpr>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let typed_args = self.check_call_args(
            Some(sig.id),
            &sig.params,
            sig.is_variadic,
            display_name,
            arg_exprs,
            prechecked_first,
            span,
        )?;
        Ok(TypedExpr {
            kind: TypedExprKind::Call {
                func: sig.id,
                args: typed_args,
            },
            ty: sig.return_type,
            span,
        })
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub(super) fn check_call_args(
        &mut self,
        callee: Option<FuncId>,
        params: &[(ParamMode, String, Type)],
        is_variadic: bool,
        display_name: &str,
        arg_exprs: &[&Expr],
        prechecked_first: Option<TypedExpr>,
        span: Span,
    ) -> Result<Vec<TypedExpr>, CompileError> {
        if self.in_global_init {
            return Err(CompileError::new(
                span,
                "function calls are not allowed in global initializers",
            ));
        }
        let fixed = params.len() - usize::from(is_variadic);
        if arg_exprs.len() < fixed || (!is_variadic && arg_exprs.len() != fixed) {
            return Err(CompileError::new(
                span,
                format!(
                    "callable '{display_name}' expects {} arguments, found {}",
                    params.len(),
                    arg_exprs.len()
                ),
            ));
        }

        let mut typed_args = Vec::with_capacity(arg_exprs.len());
        let mut arg_paths: Vec<(usize, bool, Type, PlacePath)> = Vec::new();
        let mut pre_first = prechecked_first;
        let saved_borrows = self.active_borrows.len();

        let args_res: Result<(), CompileError> = (|| {
            for (idx, (arg, (pmode, _, pty))) in arg_exprs.iter().zip(&params[..fixed]).enumerate()
            {
                match pmode {
                    ParamMode::Var => {
                        let (path_opt, typed) = if idx == 0 {
                            if let Some(pf) = pre_first.take() {
                                let p_opt = self.validate_mutable_lvalue_from_typed(&pf)?;
                                (p_opt, pf)
                            } else {
                                self.check_mutable_lvalue_arg(arg)?
                            }
                        } else {
                            self.check_mutable_lvalue_arg(arg)?
                        };
                        if typed.ty != *pty {
                            return Err(CompileError::new(
                                arg.span,
                                format!(
                                    "`var` parameter prohibits implicit widening: expected `{}`, found `{}`",
                                    self.checker.types.type_name(*pty),
                                    self.checker.types.type_name(typed.ty)
                                ),
                            ));
                        }
                        if let Some(path) = path_opt {
                            arg_paths.push((idx, true, *pty, path.clone()));
                            self.active_borrows.push(ActiveBorrow {
                                source: ActiveSource::Place(path),
                                exclusive: false,
                                reason: "mutable call argument",
                                span: arg.span,
                            });
                        }
                        self.hold_expr_borrows(&typed);
                        typed_args.push(typed);
                    }
                    ParamMode::Move => {
                        let checked = if idx == 0 {
                            if let Some(pf) = pre_first.take() {
                                self.validate_move_self_receiver(&pf, arg.span)?;
                                pf
                            } else {
                                self.check_expr_consume(arg, Some(*pty))?
                            }
                        } else {
                            self.check_expr_consume(arg, Some(*pty))?
                        };
                        if let TypedExprKind::Move { id } = checked.kind {
                            arg_paths.push((
                                idx,
                                true,
                                *pty,
                                PlacePath {
                                    root: (id, false),
                                    steps: Vec::new(),
                                },
                            ));
                        }
                        let coerced = self.coerce_to(checked, *pty, arg.span)?;
                        self.hold_expr_borrows(&coerced);
                        typed_args.push(coerced);
                    }
                    ParamMode::Val => {
                        let checked = if idx == 0 {
                            if let Some(pf) = pre_first.take() {
                                if matches!(unwrap_parens(arg).kind, ExprKind::Move(_)) {
                                    return Err(CompileError::new(
                                        arg.span,
                                        "cannot pass `move` to borrowed `self` parameter",
                                    ));
                                }
                                pf
                            } else {
                                self.check_expr(arg, Some(*pty))?
                            }
                        } else {
                            self.check_expr(arg, Some(*pty))?
                        };
                        let coerced = self.coerce_to(checked, *pty, arg.span)?;
                        if let Some(path) = self.extract_path_from_typed_expr(&coerced) {
                            if self.checker.types.is_move(*pty) {
                                self.active_borrows.push(ActiveBorrow {
                                    source: ActiveSource::Place(path.clone()),
                                    exclusive: false,
                                    reason: "borrowed call argument",
                                    span: arg.span,
                                });
                            }
                            arg_paths.push((idx, false, *pty, path));
                        }
                        self.hold_expr_borrows(&coerced);
                        typed_args.push(coerced);
                    }
                }
            }
            if is_variadic {
                let Type::Slice(slice_id) = params[fixed].2 else {
                    unreachable!("variadic parameter type")
                };
                let exclusive = arg_paths
                    .iter()
                    .filter(|p| p.1)
                    .map(|p| &p.3)
                    .collect::<Vec<_>>();
                typed_args.push(self.check_variadic_args(
                    slice_id,
                    &arg_exprs[fixed..],
                    None,
                    &exclusive,
                    span,
                )?);
            }
            Ok(())
        })();
        self.active_borrows.truncate(saved_borrows);
        args_res?;

        // Enforce §5.2 exclusive mutable borrow / move exclusivity invariant within this call.
        for a in 0..arg_paths.len() {
            for b in (a + 1)..arg_paths.len() {
                let (_, a_excl, _, ref a_path) = arg_paths[a];
                let (_, b_excl, _, ref b_path) = arg_paths[b];
                if (a_excl || b_excl) && paths_overlap(a_path, b_path) {
                    return Err(CompileError::new(
                        span,
                        "cannot pass overlapping mutable `var` or `move` arguments to the same call",
                    ));
                }
            }
        }

        self.propagate_var_argument_borrows(callee, params, &typed_args, span)?;
        Ok(typed_args)
    }

    pub(super) fn spread_element(&self, source: &TypedExpr) -> Result<Type, CompileError> {
        match source.ty {
            Type::Vec(id) => Ok(self.checker.types.vecs[id.0].elem),
            Type::List(id) => Ok(self.checker.types.lists[id.0].elem),
            Type::Slice(id) => Ok(self.checker.types.slice_def(id).elem),
            _ => Err(CompileError::new(
                source.span,
                "spread requires a vector, list, or variadic slice",
            )),
        }
    }

    pub(super) fn borrow_variadic_place(
        &mut self,
        value: &TypedExpr,
        exclusive: &[&PlacePath],
    ) -> Result<(), CompileError> {
        if let Some(path) = self.extract_path_from_typed_expr(value) {
            if exclusive.iter().any(|other| paths_overlap(other, &path)) {
                return Err(CompileError::new(
                    value.span,
                    "variadic argument overlaps a mutable or move argument",
                ));
            }
            self.check_shared_borrow(&path, value.span)?;
            self.active_borrows.push(ActiveBorrow {
                source: ActiveSource::Place(path),
                exclusive: false,
                reason: "variadic argument",
                span: value.span,
            });
        }
        Ok(())
    }

    #[inline(never)]
    pub(super) fn check_variadic_args(
        &mut self,
        slice_id: crate::types::SliceId,
        args: &[&Expr],
        mut first: Option<TypedExpr>,
        exclusive: &[&PlacePath],
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let elem = self.checker.types.slice_def(slice_id).elem;
        let ty = Type::Slice(slice_id);
        if let [arg] = args {
            if let ExprKind::Spread(source) = &arg.kind {
                let source = match first {
                    Some(s) => s,
                    None => self.check_expr(source, None)?,
                };
                let actual = self.spread_element(&source)?;
                if actual != elem
                    && !matches!((actual, elem), (Type::IfaceView(a,true),Type::IfaceView(b,false)) if a == b)
                {
                    return Err(CompileError::new(
                        arg.span,
                        format!(
                            "spread requires identical element layouts: expected {}, found {}",
                            self.checker.types.type_name(elem),
                            self.checker.types.type_name(actual)
                        ),
                    ));
                }
                self.borrow_variadic_place(&source, exclusive)?;
                self.hold_expr_borrows(&source);
                return Ok(TypedExpr {
                    kind: TypedExprKind::SpreadSlice {
                        source: Box::new(source),
                        slice_id,
                    },
                    ty,
                    span,
                });
            }
        }
        let mut elems = Vec::with_capacity(args.len());
        for arg in args {
            if matches!(arg.kind, ExprKind::Spread(_)) {
                return Err(CompileError::new(
                    arg.span,
                    "spread cannot be mixed with other variadic arguments",
                ));
            }
            let value = match first.take() {
                Some(value) => value,
                None => self.check_expr(arg, Some(elem))?,
            };
            let value = if let Type::IfaceView(iface, false) = elem {
                self.check_iface_cast(value, iface, false, arg.span)?
            } else {
                self.coerce_to(value, elem, arg.span)?
            };
            if self.checker.types.is_move(elem) || self.checker.types.contains_iface_view(elem) {
                let borrow_source = match &value.kind {
                    TypedExprKind::Cast { expr: inner, .. } => inner.as_ref(),
                    _ => &value,
                };
                self.borrow_variadic_place(borrow_source, exclusive)?;
            }
            self.hold_expr_borrows(&value);
            elems.push(value);
        }
        if !elems.is_empty() && self.checker.types.width_trits(elem) != 0 {
            let len = u32::try_from(elems.len())
                .map_err(|_| CompileError::new(span, "variadic argument count exceeds u32"))?;
            self.checker
                .types
                .intern_vec_checked(elem, len)
                .map_err(|m| CompileError::new(span, m))?;
        }
        Ok(TypedExpr {
            kind: TypedExprKind::MakeSlice { elems, slice_id },
            ty,
            span,
        })
    }

    #[inline(never)]
    pub(super) fn check_iface_call(
        &mut self,
        receiver: TypedExpr,
        iface_id: crate::types::IfaceId,
        is_var: bool,
        name: &str,
        args: &[Expr],
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let iface = &self.checker.types.ifaces[iface_id.0];
        let (method_idx, method) = iface
            .methods
            .iter()
            .enumerate()
            .find(|(_, m)| m.name == name)
            .ok_or_else(|| {
                CompileError::new(
                    span,
                    format!("interface '{}' has no method '{name}'", iface.name),
                )
            })?;
        match method.self_mode {
            Some(SelfParam::Val) => {}
            Some(SelfParam::Var) if is_var => {}
            Some(SelfParam::Var) => {
                return Err(CompileError::new(
                    span,
                    "var self method requires a mutable interface view",
                ))
            }
            _ => {
                return Err(CompileError::new(
                    span,
                    "method cannot be called through an interface view",
                ))
            }
        }
        let params: Vec<_> = method
            .params
            .iter()
            .map(|&(mode, ty)| (mode, String::new(), ty))
            .collect();
        let is_variadic = method.is_variadic;
        let ty = method.return_type;
        let mut_self = method.self_mode == Some(SelfParam::Var);
        if mut_self
            && (Self::is_slice_element(&receiver)
                || self
                    .expr_origins(&receiver)
                    .iter()
                    .any(|o| o.from_readonly_slice))
        {
            return Err(CompileError::new(
                span,
                "cannot mutably borrow a variadic slice element",
            ));
        }
        let arg_exprs = args.iter().collect::<Vec<_>>();
        let recv_path = self.extract_path_from_typed_expr(&receiver);
        if let Some(path) = &recv_path {
            if mut_self {
                self.check_exclusive_borrow(path, span, "mutably call")?;
            } else {
                self.check_shared_borrow(path, span)?;
            }
        }
        let recv_origins = self.receiver_origins(&receiver);
        self.hold_origins(&recv_origins, receiver.span);
        let args =
            self.check_call_args(None, &params, is_variadic, name, &arg_exprs, None, span)?;
        self.propagate_receiver_borrows(&recv_origins, recv_path.as_ref(), mut_self, &args, span)?;
        Ok(TypedExpr {
            kind: TypedExprKind::IfaceCall {
                receiver: Box::new(receiver),
                iface_id,
                method_idx,
                args,
            },
            ty,
            span,
        })
    }

    #[inline(never)]
    pub(super) fn check_iface_cast(
        &mut self,
        inner: TypedExpr,
        iface_id: crate::types::IfaceId,
        is_var: bool,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let ty = Type::IfaceView(iface_id, is_var);
        if matches!(inner.ty, Type::IfaceView(..)) {
            return self.coerce_to(inner, ty, span);
        }
        if is_var {
            self.validate_mutable_lvalue_from_typed(&inner)?;
        } else if let Some(path) = self.extract_path_from_typed_expr(&inner) {
            self.check_shared_borrow(&path, span)?;
        }
        let methods = self.checker.require_iface_impl(
            inner.ty,
            iface_id,
            ModuleId(self.scope.mod_id),
            self.all_scopes,
            self.mono_depth,
            span,
        )?;
        let vtable_id = self.checker.types.intern_vtable(
            inner.ty,
            iface_id,
            methods.iter().map(|m| m.id.0).collect(),
        );
        Ok(TypedExpr {
            kind: TypedExprKind::MakeIfaceView {
                expr: Box::new(inner),
                vtable_id,
                is_var,
            },
            ty,
            span,
        })
    }

    pub(super) fn finish_cmp3(
        &self,
        lt: TypedExpr,
        rt: TypedExpr,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if !lt.ty.is_int() || !rt.ty.is_int() {
            return Err(CompileError::new(
                span,
                format!(
                    "`cmp` requires balanced integer operands, found `{}` and `{}`",
                    self.checker.types.type_name(lt.ty),
                    self.checker.types.type_name(rt.ty)
                ),
            ));
        }
        let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
            CompileError::new(
                span,
                format!(
                    "incompatible operand types `{}` and `{}` for `cmp`",
                    self.checker.types.type_name(lt.ty),
                    self.checker.types.type_name(rt.ty)
                ),
            )
        })?;
        let l_span = lt.span;
        let r_span = rt.span;
        let l = self.coerce_to(lt, common, l_span)?;
        let r = self.coerce_to(rt, common, r_span)?;
        Ok(TypedExpr {
            kind: TypedExprKind::Cmp3 {
                lhs: Box::new(l),
                rhs: Box::new(r),
            },
            ty: Type::Trit,
            span,
        })
    }

    pub(super) fn check_cmp3(
        &mut self,
        lhs: &Expr,
        rhs: &Expr,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let (lt, rt) = if Self::is_untyped_literal(lhs) && !Self::is_untyped_literal(rhs) {
            let r = self.check_expr(rhs, None)?;
            let l = self.check_expr(lhs, Some(r.ty))?;
            (l, r)
        } else if !Self::is_untyped_literal(lhs) && Self::is_untyped_literal(rhs) {
            let l = self.check_expr(lhs, None)?;
            let r = self.check_expr(rhs, Some(l.ty))?;
            (l, r)
        } else {
            let l = self.check_expr(lhs, None)?;
            let r = self.check_expr(rhs, None)?;
            (l, r)
        };
        self.finish_cmp3(lt, rt, span)
    }

    pub(super) fn check_cmp3_from_lhs(
        &mut self,
        lt: TypedExpr,
        rhs: &Expr,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let r_hint = if Self::is_untyped_literal(rhs) {
            Some(lt.ty)
        } else {
            None
        };
        let rt = self.check_expr(rhs, r_hint)?;
        self.finish_cmp3(lt, rt, span)
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_method_call(
        &mut self,
        recv_expr: &Expr,
        method: &str,
        explicit_args: &[Expr],
        generics: &[TypeArg],
        hint: Option<Type>,
        span: Span,
        is_infix: bool,
    ) -> Result<TypedExpr, CompileError> {
        if method == "cmp"
            && generics.is_empty()
            && explicit_args.len() == 1
            && Self::is_untyped_literal(recv_expr)
        {
            return self.check_cmp3(recv_expr, &explicit_args[0], span);
        }
        let recv_is_move = matches!(unwrap_parens(recv_expr).kind, ExprKind::Move(_));
        let recv_typed = if recv_is_move {
            self.check_expr_consume(recv_expr, None)?
        } else {
            self.check_expr(recv_expr, None)?
        };
        self.check_method_call_on_receiver(
            recv_expr,
            recv_typed,
            recv_is_move,
            method,
            explicit_args,
            generics,
            hint,
            span,
            is_infix,
        )
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_method_call_on_receiver(
        &mut self,
        recv_expr: &Expr,
        recv_typed: TypedExpr,
        recv_is_move: bool,
        method: &str,
        explicit_args: &[Expr],
        generics: &[TypeArg],
        hint: Option<Type>,
        span: Span,
        is_infix: bool,
    ) -> Result<TypedExpr, CompileError> {
        if let Type::IfaceView(iface_id, is_var) = recv_typed.ty {
            if !generics.is_empty() || (is_infix && explicit_args.len() != 1) {
                return Err(CompileError::new(
                    span,
                    "invalid interface method invocation",
                ));
            }
            return self.check_iface_call(
                recv_typed,
                iface_id,
                is_var,
                method,
                explicit_args,
                span,
            );
        }
        if matches!(recv_typed.ty, Type::Slice(_)) && matches!(method, "len" | "is_empty") {
            if !generics.is_empty() || !explicit_args.is_empty() || is_infix {
                return Err(CompileError::new(
                    span,
                    format!("invalid arguments to slice.{method}"),
                ));
            }
            let len = TypedExpr {
                kind: TypedExprKind::SliceLen {
                    slice: Box::new(recv_typed),
                },
                ty: Type::I27,
                span,
            };
            return if method == "len" {
                Ok(len)
            } else {
                Ok(TypedExpr {
                    kind: TypedExprKind::Binary {
                        op: BinaryOp::Eq,
                        lhs: Box::new(len),
                        rhs: Box::new(TypedExpr {
                            kind: TypedExprKind::IntConst(0),
                            ty: Type::I27,
                            span,
                        }),
                    },
                    ty: Type::Bool,
                    span,
                })
            };
        }
        if recv_typed.ty == Type::String {
            let builtin = match method {
                "len" => Some((StringOp::Len, Type::I27, None)),
                "cap" => Some((StringOp::Cap, Type::I27, None)),
                "data_addr" => Some((StringOp::DataAddr, Type::I27, None)),
                "is_empty" => Some((StringOp::IsEmpty, Type::Bool, None)),
                "byte_at" => Some((StringOp::ByteAt, Type::I9, Some(Type::I27))),
                "concat" => Some((StringOp::Concat, Type::String, Some(Type::String))),
                "clone" => Some((StringOp::Clone, Type::String, None)),
                _ => None,
            };
            if let Some((op, ty, arg_ty)) = builtin {
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "built-in method `string.{method}` does not take generic parameters"
                        ),
                    ));
                }
                if is_infix || explicit_args.len() != usize::from(arg_ty.is_some()) {
                    return Err(CompileError::new(
                        span,
                        format!("invalid arguments to string.{method}"),
                    ));
                }
                let mut args = vec![recv_typed];
                if let Some(t) = arg_ty {
                    let value = self.check_expr(&explicit_args[0], Some(t))?;
                    args.push(self.coerce_to(value, t, explicit_args[0].span)?);
                }
                return Ok(TypedExpr {
                    kind: TypedExprKind::StringOp { op, args },
                    ty,
                    span,
                });
            }
        }
        if method == "cmp"
            && generics.is_empty()
            && recv_typed.ty.is_int()
            && explicit_args.len() == 1
            && !self
                .checker
                .methods
                .contains_key(&(recv_typed.ty, "cmp".to_string()))
            && !self
                .scope
                .visible_ext_methods
                .contains_key(&(recv_typed.ty, "cmp".to_string()))
            && self
                .collect_generic_ext_candidates(recv_typed.ty, "cmp", span)?
                .is_empty()
        {
            return self.check_cmp3_from_lhs(recv_typed, &explicit_args[0], span);
        }
        if let Type::Vec(vid) = recv_typed.ty {
            if let Some(builtin) = self.check_vec_builtin_method(
                recv_typed.clone(),
                vid,
                method,
                explicit_args,
                span,
                is_infix,
            )? {
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!("built-in method `vec.{method}` does not take generic parameters"),
                    ));
                }
                return Ok(builtin);
            }
        }
        if matches!(recv_typed.ty, Type::List(_)) {
            if let Some(builtin) = self.check_list_builtin_method(
                recv_typed.clone(),
                recv_is_move,
                method,
                explicit_args,
                span,
                is_infix,
            )? {
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!("built-in method `list.{method}` does not take generic parameters"),
                    ));
                }
                return Ok(builtin);
            }
        }
        if let Type::Ptr(pid) = recv_typed.ty {
            if let Some(builtin) = self.check_ptr_builtin_method(
                recv_typed.clone(),
                pid,
                method,
                explicit_args,
                span,
                is_infix,
            )? {
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!("built-in method `ptr.{method}` does not take generic parameters"),
                    ));
                }
                return Ok(builtin);
            }
        }

        if let Some(result) = self.call_generic_iface_method(
            recv_typed.ty,
            method,
            Some((recv_expr, &recv_typed)),
            explicit_args,
            generics,
            hint,
            span,
        )? {
            return Ok(result);
        }
        if let Some(sig) = self.checker.find_impl_method(
            recv_typed.ty,
            method,
            false,
            1 + explicit_args.len(),
            ModuleId(self.scope.mod_id),
            self.all_scopes,
            self.mono_depth,
            span,
        )? {
            if !generics.is_empty() || (is_infix && explicit_args.len() != 1) {
                return Err(CompileError::new(
                    span,
                    format!("invalid arguments to interface method '{method}'"),
                ));
            }
            let mut args = vec![recv_expr];
            args.extend(explicit_args);
            return self.check_call_with_args(&sig, method, &args, Some(recv_typed), span);
        }

        if let Some(inherent) = self
            .checker
            .methods
            .get(&(recv_typed.ty, method.to_string()))
            .cloned()
        {
            if !generics.is_empty() {
                return Err(CompileError::new(
                    span,
                    format!(
                        "method `{}.{method}` does not declare method-level generic parameters",
                        self.checker.types.type_name(recv_typed.ty)
                    ),
                ));
            }
            if inherent.owner_mod != self.scope.mod_id && !inherent.is_pub {
                return Err(CompileError::new(
                    span,
                    format!(
                        "method '{method}' on `{}` is private (requires `pub`)",
                        self.checker.types.type_name(recv_typed.ty)
                    ),
                ));
            }
            if method == "drop"
                && matches!(
                    recv_typed.ty,
                    Type::Struct(sid) if self.checker.types.structs[sid.0].drop_fn.is_some()
                )
            {
                return Err(CompileError::new(
                    span,
                    "explicit call to destructor `drop` is forbidden",
                ));
            }
            if is_infix && inherent.params.len() != 2 {
                return Err(CompileError::new(
                    span,
                    format!(
                        "infix method '{method}' must accept exactly 1 explicit argument (found {})",
                        inherent.params.len().saturating_sub(1)
                    ),
                ));
            }
            let mut all_args = Vec::with_capacity(1 + explicit_args.len());
            all_args.push(recv_expr);
            for a in explicit_args {
                all_args.push(a);
            }
            return self.check_call_with_args(&inherent, method, &all_args, Some(recv_typed), span);
        }

        if let Type::Struct(sid) = recv_typed.ty {
            if let Some(&m_idx) = self
                .checker
                .concrete_generic_methods
                .get(&(sid, method.to_string()))
            {
                let (def_mod, st_decl) = self.checker.concrete_struct_decls[&sid];
                let mdecl = &st_decl.methods[m_idx];
                if let Some(sp) = mdecl.self_param {
                    if def_mod.0 != self.scope.mod_id && !mdecl.is_pub {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "method '{method}' on `{}` is private (requires `pub`)",
                                self.checker.types.type_name(recv_typed.ty)
                            ),
                        ));
                    }
                    if is_infix && mdecl.params.len() != 1 {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "infix method '{method}' must accept exactly 1 explicit argument (found {})",
                                mdecl.params.len()
                            ),
                        ));
                    }
                    let all_scopes = self.all_scopes;
                    let mono_depth = self.mono_depth;
                    let arg_refs: Vec<&Expr> = explicit_args.iter().collect();
                    let dummy_recv_tr = TypeRef {
                        is_var: false,
                        nullable: false,
                        path: vec![st_decl.name.clone()],
                        generics: Vec::new(),
                        span: mdecl.span,
                    };
                    return self.check_generic_call_inferred(
                        method,
                        def_mod,
                        &mdecl.generics,
                        Some((sp, &dummy_recv_tr)),
                        &mdecl.params,
                        &mdecl.return_type,
                        SubstEnv::empty(),
                        generics,
                        &arg_refs,
                        Some((recv_expr, recv_typed)),
                        hint,
                        span,
                        |checker, method_args, sp| {
                            checker.instantiate_concrete_struct_method(
                                sid,
                                m_idx,
                                method_args,
                                all_scopes,
                                mono_depth,
                                sp,
                            )
                        },
                    );
                }
            }
            if let Some((gsid_idx, struct_args_ref)) = self.checker.types.struct_origin(sid) {
                let gsid = GenericStructId(gsid_idx);
                let struct_args = struct_args_ref.to_vec();
                let (def_mod, st_decl) = self.checker.generic_structs[gsid.0];
                if let Some((m_idx, mdecl)) = st_decl
                    .methods
                    .iter()
                    .enumerate()
                    .find(|(_, m)| m.name == method && m.self_param.is_some())
                {
                    if def_mod.0 != self.scope.mod_id && !mdecl.is_pub {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "method '{method}' on `{}` is private (requires `pub`)",
                                self.checker.types.type_name(recv_typed.ty)
                            ),
                        ));
                    }
                    if method == "drop" && self.checker.types.structs[sid.0].drop_fn.is_some() {
                        return Err(CompileError::new(
                            span,
                            "explicit call to destructor `drop` is forbidden",
                        ));
                    }
                    if is_infix && mdecl.params.len() != 1 {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "infix method '{method}' must accept exactly 1 explicit argument (found {})",
                                mdecl.params.len()
                            ),
                        ));
                    }
                    let pre_subst = build_subst_from_mono(
                        &st_decl.generics,
                        &struct_args,
                        def_mod,
                        self.all_scopes,
                        self.checker,
                    )?;
                    let all_scopes = self.all_scopes;
                    let mono_depth = self.mono_depth;
                    let arg_refs: Vec<&Expr> = explicit_args.iter().collect();
                    let dummy_recv_tr = TypeRef {
                        is_var: false,
                        nullable: false,
                        path: vec![st_decl.name.clone()],
                        generics: st_decl
                            .generics
                            .iter()
                            .map(|gp| {
                                let (gn, gs) = generic_param_name(gp);
                                TypeArg::Type(TypeRef {
                                    is_var: false,
                                    nullable: false,
                                    path: vec![gn.to_string()],
                                    generics: Vec::new(),
                                    span: gs,
                                })
                            })
                            .collect(),
                        span: mdecl.span,
                    };
                    return self.check_generic_call_inferred(
                        method,
                        def_mod,
                        &mdecl.generics,
                        Some((mdecl.self_param.unwrap(), &dummy_recv_tr)),
                        &mdecl.params,
                        &mdecl.return_type,
                        pre_subst,
                        generics,
                        &arg_refs,
                        Some((recv_expr, recv_typed)),
                        hint,
                        span,
                        |checker, method_args, sp| {
                            checker.instantiate_struct_method(
                                gsid,
                                m_idx,
                                &struct_args,
                                method_args,
                                sid,
                                all_scopes,
                                mono_depth,
                                sp,
                            )
                        },
                    );
                }
            }
        }

        if generics.is_empty() {
            if let Some(binding) = self
                .scope
                .visible_ext_methods
                .get(&(recv_typed.ty, method.to_string()))
            {
                let sig = binding.resolve(span)?;
                if is_infix && sig.params.len() != 2 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "infix method '{method}' must accept exactly 1 explicit argument (found {})",
                            sig.params.len().saturating_sub(1)
                        ),
                    ));
                }
                let mut all_args = Vec::with_capacity(1 + explicit_args.len());
                all_args.push(recv_expr);
                for a in explicit_args {
                    all_args.push(a);
                }
                return self.check_call_with_args(&sig, method, &all_args, Some(recv_typed), span);
            }
        }

        let ext_candidates = self.collect_generic_ext_candidates(recv_typed.ty, method, span)?;
        if !ext_candidates.is_empty() {
            let mut matching: Vec<GenericExtId> = Vec::new();
            for geid in ext_candidates {
                let (def_mod, decl) = self.checker.generic_exts[geid.0];
                let Some(sp) = decl.self_param else {
                    continue;
                };
                let Some(recv_tr) = &decl.receiver else {
                    continue;
                };
                let mut trial_subst = SubstEnv::empty();
                let mut trial_exp = HashSet::new();
                if unify_type_ref(
                    recv_tr,
                    recv_typed.ty,
                    def_mod,
                    self.all_scopes,
                    &decl.generics,
                    &mut trial_subst,
                    &mut trial_exp,
                    self.checker,
                    sp != SelfParam::Var,
                    recv_typed.span,
                )
                .is_ok()
                {
                    matching.push(geid);
                }
            }
            if matching.len() > 1 {
                return Err(CompileError::new(
                    span,
                    format!(
                        "ambiguous generic extension method '{method}' on `{}`",
                        self.checker.types.type_name(recv_typed.ty)
                    ),
                ));
            }
            if let Some(&geid) = matching.first() {
                let (def_mod, decl) = self.checker.generic_exts[geid.0];
                let sp = decl.self_param.unwrap();
                let recv_tr = decl.receiver.as_ref().unwrap();
                if is_infix && decl.params.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "infix method '{method}' must accept exactly 1 explicit argument (found {})",
                            decl.params.len()
                        ),
                    ));
                }
                let all_scopes = self.all_scopes;
                let mono_depth = self.mono_depth;
                let arg_refs: Vec<&Expr> = explicit_args.iter().collect();
                return self.check_generic_call_inferred(
                    method,
                    def_mod,
                    &decl.generics,
                    Some((sp, recv_tr)),
                    &decl.params,
                    &decl.return_type,
                    SubstEnv::empty(),
                    generics,
                    &arg_refs,
                    Some((recv_expr, recv_typed)),
                    hint,
                    span,
                    |checker, method_args, sp| {
                        checker.instantiate_ext_method(
                            geid,
                            method_args,
                            all_scopes,
                            mono_depth,
                            sp,
                        )
                    },
                );
            }
        } else if !generics.is_empty()
            && self
                .scope
                .visible_ext_methods
                .contains_key(&(recv_typed.ty, method.to_string()))
        {
            return Err(CompileError::new(
                span,
                format!(
                    "extension method `{}.{method}` does not declare generic parameters",
                    self.checker.types.type_name(recv_typed.ty)
                ),
            ));
        }

        Err(CompileError::new(
            span,
            format!(
                "type `{}` has no method '{method}'",
                self.checker.types.type_name(recv_typed.ty)
            ),
        ))
    }

    pub(super) fn check_ptr_builtin_method(
        &mut self,
        recv_typed: TypedExpr,
        pid: crate::types::PtrId,
        method: &str,
        explicit_args: &[Expr],
        span: Span,
        is_infix: bool,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let pdef = self.checker.types.ptrs[pid.0].clone();
        match method {
            "is_null" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`ptr.is_null()` takes 0 arguments"));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::PtrIsNull {
                        ptr: Box::new(recv_typed),
                    },
                    ty: Type::Bool,
                    span,
                }))
            }
            "addr" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`ptr.addr()` takes 0 arguments"));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::PtrAddr {
                        ptr: Box::new(recv_typed),
                    },
                    ty: Type::I27,
                    span,
                }))
            }
            "offset" => {
                if !self.in_unsafe {
                    return Err(CompileError::new(
                        span,
                        "`ptr.offset(...)` requires an `unsafe { ... }` block",
                    ));
                }
                if pdef.nullable {
                    return Err(CompileError::new(
                        span,
                        "cannot call `.offset()` on nullable pointer `ptr<T>?`",
                    ));
                }
                if pdef.elem == Type::Unit {
                    return Err(CompileError::new(
                        span,
                        "cannot compute pointer offset on `ptr<unit>`",
                    ));
                }
                if is_infix || explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        "`ptr.offset(count)` expects 1 integer argument",
                    ));
                }
                let cnt = self.check_expr(&explicit_args[0], Some(Type::I27))?;
                if !cnt.ty.is_int() {
                    return Err(CompileError::new(
                        explicit_args[0].span,
                        format!(
                            "`ptr.offset` expects balanced integer count, found `{}`",
                            self.checker.types.type_name(cnt.ty)
                        ),
                    ));
                }
                let cnt_i27 = self.coerce_to(cnt, Type::I27, explicit_args[0].span)?;
                let stride = self.checker.types.width_trits(pdef.elem);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::PtrOffset {
                        ptr: Box::new(recv_typed),
                        count: Box::new(cnt_i27),
                        elem_width_trits: stride,
                    },
                    ty: Type::Ptr(pid),
                    span,
                }))
            }
            _ => Ok(None),
        }
    }

    pub(super) fn check_list_builtin_method(
        &mut self,
        recv_typed: TypedExpr,
        recv_is_move: bool,
        method: &str,
        explicit_args: &[Expr],
        span: Span,
        is_infix: bool,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let Type::List(lid) = recv_typed.ty else {
            unreachable!("check_list_builtin_method requires Type::List receiver");
        };
        let ldef = self.checker.types.lists[lid.0].clone();
        let err_struct = Type::Struct(self.checker.types.error_struct);
        let require_var_recv = |this: &Self| -> Result<Option<PlacePath>, CompileError> {
            if recv_is_move {
                return Err(CompileError::new(
                    span,
                    format!("cannot pass `move` to mutable `var self` method `list.{method}`"),
                ));
            }
            this.validate_mutable_lvalue_from_typed(&recv_typed)
        };
        match method {
            "len" | "cap" | "data_addr" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!("`list.{method}()` takes 0 arguments"),
                    ));
                }
                let op = match method {
                    "len" => ListOp::Len,
                    "cap" => ListOp::Cap,
                    _ => ListOp::DataAddr,
                };
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::I27,
                    span,
                }))
            }
            "is_empty" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        "`list.is_empty()` takes 0 arguments",
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::IsEmpty,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::Bool,
                    span,
                }))
            }
            "sum" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`list.sum()` cannot be used inside global initializers",
                    ));
                }
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`list.sum()` takes 0 arguments"));
                }
                if !ldef.elem.is_int() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`list.sum()` requires balanced integer elements, found `{}`",
                            self.checker.types.type_name(recv_typed.ty)
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Sum,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: ldef.elem,
                    span,
                }))
            }
            "push" | "try_push" => {
                let recv_path = require_var_recv(self)?;
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`list.{method}` expects 1 argument (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                let item = self.with_borrow_guard(
                    recv_path.clone(),
                    false,
                    "list push receiver",
                    span,
                    |this| this.check_expr_consume(&explicit_args[0], Some(ldef.elem)),
                )?;
                if self.reachable {
                    if let Some(PlacePath {
                        root: (id, false), ..
                    }) = recv_path
                    {
                        if !self.init.must_live.contains(&id) {
                            return Err(CompileError::new(
                                span,
                                "list receiver was moved while evaluating push argument",
                            ));
                        }
                    }
                }
                let item = self.coerce_to(item, ldef.elem, explicit_args[0].span)?;
                let (op, ret_ty) = if method == "push" {
                    (ListOp::Push, Type::Unit)
                } else {
                    let res_id = self.checker.types.intern_result(Type::Unit, err_struct);
                    (ListOp::TryPush, Type::Enum(res_id))
                };
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op,
                        list_id: lid,
                        args: vec![recv_typed, item],
                    },
                    ty: ret_ty,
                    span,
                }))
            }
            "pop" => {
                require_var_recv(self)?;
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`list.pop()` takes 0 arguments"));
                }
                let res_id = self.checker.types.intern_result(ldef.elem, err_struct);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Pop,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::Enum(res_id),
                    span,
                }))
            }
            "clear" => {
                require_var_recv(self)?;
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`list.clear()` takes 0 arguments"));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Clear,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::Unit,
                    span,
                }))
            }
            _ => Ok(None),
        }
    }

    pub(super) fn check_vec_builtin_method(
        &mut self,
        recv_typed: TypedExpr,
        vid: VecId,
        method: &str,
        explicit_args: &[Expr],
        span: Span,
        is_infix: bool,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let vdef = self.checker.types.vecs[vid.0].clone();
        match method {
            "len" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`vec.len()` takes 0 arguments (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::VecLen {
                        vec: Box::new(recv_typed),
                        len: vdef.len,
                    },
                    ty: Type::I27,
                    span,
                }))
            }
            "sum" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`vec.sum()` cannot be used inside global initializers",
                    ));
                }
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`vec.sum()` takes 0 arguments (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                if !vdef.elem.is_int() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`sum()` requires balanced integer vector elements, found `{}`",
                            self.checker.types.type_name(recv_typed.ty)
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::VecSum {
                        vec: Box::new(recv_typed),
                        vec_id: vid,
                    },
                    ty: vdef.elem,
                    span,
                }))
            }
            "dot" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`dot` cannot be used inside global initializers",
                    ));
                }
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`dot` expects 1 vector argument (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                if !vdef.elem.is_int() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`dot` requires balanced integer vectors, found `{}`",
                            self.checker.types.type_name(recv_typed.ty)
                        ),
                    ));
                }
                let rhs = self.check_expr(&explicit_args[0], Some(Type::Vec(vid)))?;
                if rhs.ty != Type::Vec(vid) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`dot` operand type mismatch: expected `{}`, found `{}`",
                            self.checker.types.type_name(Type::Vec(vid)),
                            self.checker.types.type_name(rhs.ty)
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::VecDot {
                        lhs: Box::new(recv_typed),
                        rhs: Box::new(rhs),
                        vec_id: vid,
                    },
                    ty: vdef.elem,
                    span,
                }))
            }
            "tdot" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`tdot` cannot be used inside global initializers",
                    ));
                }
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`tdot` expects 1 vector argument (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                if vdef.elem == Type::Trit {
                    let rhs = self.check_expr(&explicit_args[0], None)?;
                    let Type::Vec(rvid) = rhs.ty else {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "`tdot` requires an integer vector matching length {}, found `{}`",
                                vdef.len,
                                self.checker.types.type_name(rhs.ty)
                            ),
                        ));
                    };
                    let rv = self.checker.types.vecs[rvid.0].clone();
                    if rv.len != vdef.len || !rv.elem.is_int() {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "`tdot` incompatible operands `{}` and `{}`",
                                self.checker.types.type_name(Type::Vec(vid)),
                                self.checker.types.type_name(rhs.ty)
                            ),
                        ));
                    }
                    let (int_vec_id, int_is_lhs, out_ty) = if rv.elem == Type::Trit {
                        (vid, true, Type::Trit)
                    } else {
                        (rvid, false, rv.elem)
                    };
                    Ok(Some(TypedExpr {
                        kind: TypedExprKind::VecTDot {
                            lhs: Box::new(recv_typed),
                            rhs: Box::new(rhs),
                            int_vec_id,
                            int_is_lhs,
                        },
                        ty: out_ty,
                        span,
                    }))
                } else if vdef.elem.is_int() {
                    let trit_vid = self
                        .checker
                        .types
                        .intern_vec_checked(Type::Trit, vdef.len)
                        .map_err(|m| CompileError::new(span, m))?;
                    let expected_trit_ty = Type::Vec(trit_vid);
                    let rhs = self.check_expr(&explicit_args[0], Some(expected_trit_ty))?;
                    if rhs.ty != expected_trit_ty {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "`tdot` with `{}` expects `{}`, found `{}`",
                                self.checker.types.type_name(Type::Vec(vid)),
                                self.checker.types.type_name(expected_trit_ty),
                                self.checker.types.type_name(rhs.ty)
                            ),
                        ));
                    }
                    Ok(Some(TypedExpr {
                        kind: TypedExprKind::VecTDot {
                            lhs: Box::new(recv_typed),
                            rhs: Box::new(rhs),
                            int_vec_id: vid,
                            int_is_lhs: true,
                        },
                        ty: vdef.elem,
                        span,
                    }))
                } else {
                    Err(CompileError::new(
                        span,
                        format!(
                            "`tdot` requires integer and `trit` vectors, found `{}`",
                            self.checker.types.type_name(Type::Vec(vid))
                        ),
                    ))
                }
            }
            _ => Ok(None),
        }
    }

    pub(super) fn result_constructor(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let (receiver, member, args): (Option<&Expr>, &str, &[Expr]) = match &expr.kind {
            ExprKind::MemberAccess { target, member } => (Some(target), member, &[]),
            ExprKind::MemberCall {
                target,
                member,
                args,
                generics,
            } if generics.is_empty() => (Some(target), member, args),
            ExprKind::Ident(name) => (None, name, &[]),
            ExprKind::Call {
                callee,
                args,
                generics,
            } if generics.is_empty() => match &callee.kind {
                ExprKind::Ident(name) => (None, name, args),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let idx = match member {
            "Ok" => 0,
            "Err" => 1,
            _ => return Ok(None),
        };
        let ty = match receiver.map(|e| &e.kind) {
            Some(ExprKind::GenericInst { target, generics }) if matches!(&target.kind,ExprKind::Ident(n) if n=="Result") => {
                resolve_type(
                    &TypeRef {
                        is_var: false,
                        nullable: false,
                        path: vec!["Result".into()],
                        generics: generics.clone(),
                        span: expr.span,
                    },
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
                )?
            }
            Some(ExprKind::Ident(n)) if n == "Result" => hint.ok_or_else(|| {
                CompileError::new(expr.span, "Result constructor needs a Result type context")
            })?,
            None if !self.has_value(member) => match hint {
                Some(ty) => ty,
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
        let Type::Enum(eid) = ty else {
            return Ok(None);
        };
        if self.checker.types.result_types(eid).is_none() {
            return Ok(None);
        }
        let fields = self.checker.types.enums[eid.0].variants[idx].fields.clone();
        if args.len() != fields.len() {
            return Err(CompileError::new(
                expr.span,
                format!("{member} expects {} arguments", fields.len()),
            ));
        }
        let mut values = Vec::new();
        for (a, f) in args.iter().zip(fields) {
            let checked = self.check_expr_consume(a, Some(f.ty))?;
            values.push((f.offset_trits, self.coerce_to(checked, f.ty, a.span)?));
        }
        Ok(Some(TypedExpr {
            kind: TypedExprKind::EnumConstruct {
                enum_id: eid,
                variant_idx: idx,
                args: values,
            },
            ty,
            span: expr.span,
        }))
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_member_call_expr(
        &mut self,
        target: &Expr,
        member: &str,
        generics: &[TypeArg],
        args: &[Expr],
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if let ExprKind::GenericInst {
            target: gen_target,
            generics: gen_args,
        } = &target.kind
        {
            if matches!(&gen_target.kind, ExprKind::Ident(n) if n == "list") {
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!("built-in `list<T>.{member}` does not take method-level generic parameters"),
                    ));
                }
                let list_ty = resolve_type(
                    &TypeRef {
                        is_var: false,
                        nullable: false,
                        path: vec!["list".into()],
                        generics: gen_args.clone(),
                        span: target.span,
                    },
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
                )?;
                let Type::List(lid) = list_ty else {
                    unreachable!("checked list<T> type")
                };
                return match member {
                    "new" => {
                        if !args.is_empty() {
                            return Err(CompileError::new(
                                span,
                                "`list<T>.new()` expects 0 arguments",
                            ));
                        }
                        Ok(TypedExpr {
                            kind: TypedExprKind::ListOp {
                                op: ListOp::New,
                                list_id: lid,
                                args: Vec::new(),
                            },
                            ty: Type::List(lid),
                            span,
                        })
                    }
                    "with_capacity" => {
                        if args.len() != 1 {
                            return Err(CompileError::new(
                                span,
                                "`list<T>.with_capacity(cap)` expects 1 argument",
                            ));
                        }
                        let cap_checked = self.check_expr(&args[0], Some(Type::I27))?;
                        let cap_i27 = self.coerce_to(cap_checked, Type::I27, args[0].span)?;
                        let err_ty = Type::Struct(self.checker.types.error_struct);
                        let res_eid = self.checker.types.intern_result(Type::List(lid), err_ty);
                        Ok(TypedExpr {
                            kind: TypedExprKind::ListOp {
                                op: ListOp::WithCapacity,
                                list_id: lid,
                                args: vec![cap_i27],
                            },
                            ty: Type::Enum(res_eid),
                            span,
                        })
                    }
                    _ => Err(CompileError::new(
                        span,
                        format!("`list<T>` has no static constructor '{member}'"),
                    )),
                };
            }

            if let Some(tpath) = extract_ast_path(gen_target) {
                if !self.has_value(&tpath[0]) {
                    let recv_ty = resolve_type(
                        &TypeRef {
                            is_var: false,
                            nullable: false,
                            path: tpath.clone(),
                            generics: gen_args.clone(),
                            span: target.span,
                        },
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.checker,
                        &self.subst,
                        true,
                        self.mono_depth,
                    )?;
                    let tname = tpath.join(".");
                    if let Some(result) = self.call_generic_iface_method(
                        recv_ty, member, None, args, generics, hint, span,
                    )? {
                        return Ok(result);
                    }
                    if let Some(sig) = self.checker.find_impl_method(
                        recv_ty,
                        member,
                        true,
                        args.len(),
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.mono_depth,
                        span,
                    )? {
                        if !generics.is_empty() {
                            return Err(CompileError::new(
                                span,
                                format!("associated function '{member}' is not generic"),
                            ));
                        }
                        let args = args.iter().collect::<Vec<_>>();
                        return self.check_call_with_args(&sig, member, &args, None, span);
                    }
                    if let Type::Struct(sid) = recv_ty {
                        if let Some((gsid_idx, struct_args_ref)) =
                            self.checker.types.struct_origin(sid)
                        {
                            let gsid = GenericStructId(gsid_idx);
                            let struct_args = struct_args_ref.to_vec();
                            let (def_mod, st_decl) = self.checker.generic_structs[gsid.0];
                            if let Some((m_idx, mdecl)) = st_decl
                                .methods
                                .iter()
                                .enumerate()
                                .find(|(_, m)| m.name == member)
                            {
                                if mdecl.self_param.is_some() {
                                    return Err(CompileError::new(
                                        span,
                                        format!(
                                            "method `{tname}.{member}` expects a receiver value (`self`)"
                                        ),
                                    ));
                                }
                                if def_mod.0 != self.scope.mod_id && !mdecl.is_pub {
                                    return Err(CompileError::new(
                                        span,
                                        format!(
                                            "associated function `{tname}.{member}` is private (requires `pub`)"
                                        ),
                                    ));
                                }
                                let pre_subst = build_subst_from_mono(
                                    &st_decl.generics,
                                    &struct_args,
                                    def_mod,
                                    self.all_scopes,
                                    self.checker,
                                )?;
                                let all_scopes = self.all_scopes;
                                let mono_depth = self.mono_depth;
                                let arg_refs: Vec<&Expr> = args.iter().collect();
                                return self.check_generic_call_inferred(
                                    &format!("{tname}.{member}"),
                                    def_mod,
                                    &mdecl.generics,
                                    None,
                                    &mdecl.params,
                                    &mdecl.return_type,
                                    pre_subst,
                                    generics,
                                    &arg_refs,
                                    None,
                                    hint,
                                    span,
                                    |checker, method_args, sp| {
                                        checker.instantiate_struct_method(
                                            gsid,
                                            m_idx,
                                            &struct_args,
                                            method_args,
                                            sid,
                                            all_scopes,
                                            mono_depth,
                                            sp,
                                        )
                                    },
                                );
                            }
                        }
                    }
                    if let Some(sig) = self
                        .checker
                        .static_methods
                        .get(&(recv_ty, member.to_string()))
                        .cloned()
                    {
                        if !generics.is_empty() {
                            return Err(CompileError::new(
                                span,
                                format!("associated function `{tname}.{member}` is not generic"),
                            ));
                        }
                        if sig.owner_mod != self.scope.mod_id && !sig.is_pub {
                            return Err(CompileError::new(
                                span,
                                format!(
                                    "associated function `{tname}.{member}` is private (requires `pub`)"
                                ),
                            ));
                        }
                        let arg_refs: Vec<&Expr> = args.iter().collect();
                        return self.check_call_with_args(
                            &sig,
                            &format!("{tname}.{member}"),
                            &arg_refs,
                            None,
                            span,
                        );
                    }
                    if let Type::Enum(eid) = recv_ty {
                        return self
                            .check_enum_variant_ctor(eid, &tname, member, generics, args, span);
                    }
                    return Err(CompileError::new(
                        span,
                        format!("type `{tname}` has no associated function '{member}'"),
                    ));
                }
            }
        }
        if let Some(tpath) = extract_ast_path(target) {
            if !self.has_value(&tpath[0]) {
                if tpath == ["string"] && member == "from_raw_parts" {
                    if !generics.is_empty() {
                        return Err(CompileError::new(
                            span,
                            "`string.from_raw_parts` is not generic",
                        ));
                    }
                    if !self.in_unsafe || args.len() != 3 {
                        return Err(CompileError::new(
                            span,
                            "string.from_raw_parts requires three i27 arguments inside unsafe",
                        ));
                    }
                    let mut parts = Vec::new();
                    for arg in args {
                        let v = self.check_expr(arg, Some(Type::I27))?;
                        parts.push(self.coerce_to(v, Type::I27, arg.span)?);
                    }
                    return Ok(TypedExpr {
                        kind: TypedExprKind::StringOp {
                            op: StringOp::FromRawParts,
                            args: parts,
                        },
                        ty: Type::String,
                        span,
                    });
                }

                let recv_ty = if tpath.len() == 1 {
                    self.subst.types.get(&tpath[0]).copied()
                } else {
                    None
                };
                if let Some(recv_ty) = recv_ty.or_else(|| {
                    resolve_type_path(
                        &tpath,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        true,
                        span,
                    )
                    .ok()
                }) {
                    let tname = tpath.join(".");
                    if let Some(result) = self.call_generic_iface_method(
                        recv_ty, member, None, args, generics, hint, span,
                    )? {
                        return Ok(result);
                    }
                    if let Some(sig) = self.checker.find_impl_method(
                        recv_ty,
                        member,
                        true,
                        args.len(),
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.mono_depth,
                        span,
                    )? {
                        if !generics.is_empty() {
                            return Err(CompileError::new(
                                span,
                                format!("associated function '{member}' is not generic"),
                            ));
                        }
                        let args = args.iter().collect::<Vec<_>>();
                        return self.check_call_with_args(&sig, member, &args, None, span);
                    }
                    if let Some(sig) = self
                        .checker
                        .static_methods
                        .get(&(recv_ty, member.to_string()))
                        .cloned()
                    {
                        if !generics.is_empty() {
                            return Err(CompileError::new(
                                span,
                                format!("associated function `{tname}.{member}` is not generic"),
                            ));
                        }
                        if sig.owner_mod != self.scope.mod_id && !sig.is_pub {
                            return Err(CompileError::new(
                                span,
                                format!(
                                    "associated function `{tname}.{member}` is private (requires `pub`)"
                                ),
                            ));
                        }
                        let arg_refs: Vec<&Expr> = args.iter().collect();
                        return self.check_call_with_args(
                            &sig,
                            &format!("{tname}.{member}"),
                            &arg_refs,
                            None,
                            span,
                        );
                    }
                    if let Type::Struct(sid) = recv_ty {
                        if let Some(&m_idx) = self
                            .checker
                            .concrete_generic_methods
                            .get(&(sid, member.to_string()))
                        {
                            let (def_mod, st_decl) = self.checker.concrete_struct_decls[&sid];
                            let mdecl = &st_decl.methods[m_idx];
                            if mdecl.self_param.is_some() {
                                return Err(CompileError::new(
                                    span,
                                    format!(
                                        "method `{tname}.{member}` expects a receiver value (`self`)"
                                    ),
                                ));
                            }
                            if def_mod.0 != self.scope.mod_id && !mdecl.is_pub {
                                return Err(CompileError::new(
                                    span,
                                    format!(
                                        "associated function `{tname}.{member}` is private (requires `pub`)"
                                    ),
                                ));
                            }
                            let all_scopes = self.all_scopes;
                            let mono_depth = self.mono_depth;
                            let arg_refs: Vec<&Expr> = args.iter().collect();
                            return self.check_generic_call_inferred(
                                &format!("{tname}.{member}"),
                                def_mod,
                                &mdecl.generics,
                                None,
                                &mdecl.params,
                                &mdecl.return_type,
                                SubstEnv::empty(),
                                generics,
                                &arg_refs,
                                None,
                                hint,
                                span,
                                |checker, method_args, sp| {
                                    checker.instantiate_concrete_struct_method(
                                        sid,
                                        m_idx,
                                        method_args,
                                        all_scopes,
                                        mono_depth,
                                        sp,
                                    )
                                },
                            );
                        }
                    }
                    if let Type::Enum(eid) = recv_ty {
                        return self
                            .check_enum_variant_ctor(eid, &tname, member, generics, args, span);
                    }
                    return Err(CompileError::new(
                        span,
                        format!("type `{tname}` has no associated function '{member}'"),
                    ));
                }

                if let Ok(tpl) = resolve_generic_type_path(
                    &tpath,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    target.span,
                ) {
                    let tname = tpath.join(".");
                    match tpl {
                        GenericTypeTemplate::Interface(_) => {
                            return Err(CompileError::new(
                                span,
                                "associated functions require a concrete implementing type",
                            ))
                        }
                        GenericTypeTemplate::Struct(gsid) => {
                            let (def_mod, st_decl) = self.checker.generic_structs[gsid.0];
                            let Some((m_idx, mdecl)) = st_decl
                                .methods
                                .iter()
                                .enumerate()
                                .find(|(_, m)| m.name == member)
                            else {
                                return Err(CompileError::new(
                                    span,
                                    format!("type `{tname}` has no associated function '{member}'"),
                                ));
                            };
                            if mdecl.self_param.is_some() {
                                return Err(CompileError::new(
                                    span,
                                    format!(
                                        "method `{tname}.{member}` expects a receiver value (`self`)"
                                    ),
                                ));
                            }
                            if def_mod.0 != self.scope.mod_id && !mdecl.is_pub {
                                return Err(CompileError::new(
                                    span,
                                    format!(
                                        "associated function `{tname}.{member}` is private (requires `pub`)"
                                    ),
                                ));
                            }
                            if !generics.is_empty() {
                                return Err(CompileError::new(
                                    span,
                                    format!("specify generic arguments on `{tname}<...>.{member}`"),
                                ));
                            }
                            let mut all_params = st_decl.generics.clone();
                            all_params.extend(mdecl.generics.clone());
                            let split_at = st_decl.generics.len();
                            let all_scopes = self.all_scopes;
                            let mono_depth = self.mono_depth;
                            let arg_refs: Vec<&Expr> = args.iter().collect();
                            return self.check_generic_call_inferred(
                                &format!("{tname}.{member}"),
                                def_mod,
                                &all_params,
                                None,
                                &mdecl.params,
                                &mdecl.return_type,
                                SubstEnv::empty(),
                                &[],
                                &arg_refs,
                                None,
                                hint,
                                span,
                                |checker, combined_args, sp| {
                                    let s_args = combined_args[..split_at].to_vec();
                                    let m_args = &combined_args[split_at..];
                                    let sid = checker.instantiate_struct(
                                        gsid,
                                        s_args.clone(),
                                        all_scopes,
                                        mono_depth,
                                        true,
                                        sp,
                                    )?;
                                    checker.instantiate_struct_method(
                                        gsid,
                                        m_idx,
                                        &s_args,
                                        m_args.to_vec(),
                                        sid,
                                        all_scopes,
                                        mono_depth,
                                        sp,
                                    )
                                },
                            );
                        }
                        GenericTypeTemplate::Enum(geid) => {
                            if !generics.is_empty() {
                                return Err(CompileError::new(
                                    span,
                                    format!("specify generic arguments on `{tname}<...>.{member}`"),
                                ));
                            }
                            let (def_mod, edecl) = self.checker.generic_enums[geid.0];
                            let Some((vidx, vdecl)) = edecl
                                .variants
                                .iter()
                                .enumerate()
                                .find(|(_, v)| v.name == member)
                            else {
                                return Err(CompileError::new(
                                    span,
                                    format!("enum '{tname}' has no variant '{member}'"),
                                ));
                            };
                            if args.len() != vdecl.fields.len() {
                                return Err(CompileError::new(
                                    span,
                                    format!(
                                        "variant '{tname}.{member}' expects {} argument(s), found {}",
                                        vdecl.fields.len(),
                                        args.len()
                                    ),
                                ));
                            }
                            let trial_subst = match hint {
                                Some(Type::Enum(heid)) => {
                                    match self.checker.types.enum_origin(heid) {
                                        Some((orig_id, orig_args)) if orig_id == geid.0 => {
                                            let cloned = orig_args.to_vec();
                                            build_subst_from_mono(
                                                &edecl.generics,
                                                &cloned,
                                                def_mod,
                                                self.all_scopes,
                                                self.checker,
                                            )?
                                        }
                                        _ => SubstEnv::empty(),
                                    }
                                }
                                _ => SubstEnv::empty(),
                            };
                            let mut infer_subst = SubstEnv::empty();
                            let mut expandable = HashSet::new();
                            let mut raw_checked = Vec::with_capacity(args.len());
                            for (a, fdecl) in args.iter().zip(&vdecl.fields) {
                                let f_hint = try_resolve_type_partial(
                                    &fdecl.ty,
                                    def_mod,
                                    self.all_scopes,
                                    self.checker,
                                    &infer_subst,
                                )
                                .or_else(|| {
                                    try_resolve_type_partial(
                                        &fdecl.ty,
                                        def_mod,
                                        self.all_scopes,
                                        self.checker,
                                        &trial_subst,
                                    )
                                });
                                let checked = self.check_expr_consume(a, f_hint)?;
                                unify_type_ref(
                                    &fdecl.ty,
                                    checked.ty,
                                    def_mod,
                                    self.all_scopes,
                                    &edecl.generics,
                                    &mut infer_subst,
                                    &mut expandable,
                                    self.checker,
                                    true,
                                    a.span,
                                )?;
                                self.hold_expr_borrows(&checked);
                                raw_checked.push((checked, a.span));
                            }
                            for (k, v) in trial_subst.types {
                                infer_subst.types.entry(k).or_insert(v);
                            }
                            for (k, v) in trial_subst.consts {
                                infer_subst.consts.entry(k).or_insert(v);
                            }
                            let mut mono_args = Vec::with_capacity(edecl.generics.len());
                            for gp in &edecl.generics {
                                match gp {
                                    GenericParam::Type { name, .. } => {
                                        let Some(&ty) = infer_subst.types.get(name) else {
                                            return Err(CompileError::new(
                                                span,
                                                format!(
                                                    "cannot infer generic type parameter `{name}` for `{tname}.{member}`; specify `{tname}<...>.{member}` explicitly"
                                                ),
                                            ));
                                        };
                                        mono_args.push(MonoArg::Type(ty));
                                    }
                                    GenericParam::Const { name, .. } => {
                                        let Some(&(val, _)) = infer_subst.consts.get(name) else {
                                            return Err(CompileError::new(
                                                span,
                                                format!(
                                                    "cannot infer const generic parameter `{name}` for `{tname}.{member}`; specify `{tname}<...>.{member}` explicitly"
                                                ),
                                            ));
                                        };
                                        mono_args.push(MonoArg::Const(val));
                                    }
                                }
                            }
                            let eid = self.checker.instantiate_enum(
                                geid,
                                mono_args,
                                self.all_scopes,
                                self.mono_depth,
                                true,
                                span,
                            )?;
                            let vdef = self.checker.types.enums[eid.0].variants[vidx].clone();
                            let mut typed_args = Vec::with_capacity(raw_checked.len());
                            for ((checked, aspan), fdef) in
                                raw_checked.into_iter().zip(&vdef.fields)
                            {
                                let coerced = self.coerce_to(checked, fdef.ty, aspan)?;
                                self.hold_expr_borrows(&coerced);
                                typed_args.push((fdef.offset_trits, coerced));
                            }
                            return Ok(TypedExpr {
                                kind: TypedExprKind::EnumConstruct {
                                    enum_id: eid,
                                    variant_idx: vidx,
                                    args: typed_args,
                                },
                                ty: Type::Enum(eid),
                                span,
                            });
                        }
                    }
                }

                if let Ok(mid) = resolve_module_path(self.scope, self.all_scopes, &tpath, span) {
                    let tscope = &self.all_scopes[mid.0];
                    if generics.is_empty() {
                        if let Some(fb) = tscope.export_funcs.get(member) {
                            let sig = fb.resolve(span)?;
                            let arg_refs: Vec<&Expr> = args.iter().collect();
                            return self.check_call_with_args(
                                &sig,
                                &format!("{}.{member}", tpath.join(".")),
                                &arg_refs,
                                None,
                                span,
                            );
                        }
                    } else if tscope.export_funcs.contains_key(member) {
                        return Err(CompileError::new(
                            span,
                            format!("function `{}.{member}` is not generic", tpath.join(".")),
                        ));
                    }
                    if let Some(gfb) = tscope.export_generic_funcs.get(member) {
                        let gfid = gfb.resolve(span)?;
                        let (def_mod, fdecl) = self.checker.generic_funcs[gfid.0];
                        let all_scopes = self.all_scopes;
                        let mono_depth = self.mono_depth;
                        let arg_refs: Vec<&Expr> = args.iter().collect();
                        return self.check_generic_call_inferred(
                            &format!("{}.{member}", tpath.join(".")),
                            def_mod,
                            &fdecl.generics,
                            None,
                            &fdecl.params,
                            &fdecl.return_type,
                            SubstEnv::empty(),
                            generics,
                            &arg_refs,
                            None,
                            hint,
                            span,
                            |checker, mono_args, sp| {
                                checker.instantiate_top_func(
                                    gfid, mono_args, all_scopes, mono_depth, sp,
                                )
                            },
                        );
                    }
                    let msg = if tscope.own_funcs.contains_key(member)
                        || tscope.own_generic_funcs.contains_key(member)
                    {
                        format!(
                            "function '{member}' in module '{}' is private (requires `pub`)",
                            tpath.join(".")
                        )
                    } else {
                        format!(
                            "module '{}' has no exported function '{member}'",
                            tpath.join(".")
                        )
                    };
                    return Err(CompileError::new(span, msg));
                }
            }
        }
        self.check_method_call(target, member, args, generics, hint, span, false)
    }

    #[inline(never)]
    pub(super) fn check_call(
        &mut self,
        name: &str,
        generics: &[TypeArg],
        args: &[Expr],
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if self.in_global_init {
            return Err(CompileError::new(
                span,
                "function calls are not allowed in global initializers",
            ));
        }
        if let Some(sig) = self.lookup_func(name, span)? {
            if !generics.is_empty() {
                return Err(CompileError::new(
                    span,
                    format!("function '{name}' is not generic"),
                ));
            }
            let arg_refs: Vec<&Expr> = args.iter().collect();
            return self.check_call_with_args(&sig, name, &arg_refs, None, span);
        }
        if let Some(gfid) = self.lookup_generic_func(name, span)? {
            let (def_mod, fdecl) = self.checker.generic_funcs[gfid.0];
            let all_scopes = self.all_scopes;
            let mono_depth = self.mono_depth;
            let arg_refs: Vec<&Expr> = args.iter().collect();
            return self.check_generic_call_inferred(
                name,
                def_mod,
                &fdecl.generics,
                None,
                &fdecl.params,
                &fdecl.return_type,
                SubstEnv::empty(),
                generics,
                &arg_refs,
                None,
                hint,
                span,
                |checker, mono_args, sp| {
                    checker.instantiate_top_func(gfid, mono_args, all_scopes, mono_depth, sp)
                },
            );
        }
        if name == "select3" {
            if !generics.is_empty() {
                return Err(CompileError::new(span, "`select3` is not generic"));
            }
            return self.check_select3_builtin(args, hint, span);
        }
        if name == "ptr_of" || name == "var_ptr_of" {
            if !generics.is_empty() {
                return Err(CompileError::new(span, format!("`{name}` is not generic")));
            }
            let is_var = name == "var_ptr_of";
            if !self.in_unsafe {
                return Err(CompileError::new(
                    span,
                    format!("`{name}(...)` requires an `unsafe {{ ... }}` block"),
                ));
            }
            if args.len() != 1 {
                return Err(CompileError::new(
                    span,
                    format!(
                        "`{name}` expects 1 addressable argument, found {}",
                        args.len()
                    ),
                ));
            }
            return self.check_ptr_of_builtin(&args[0], is_var, span);
        }
        Err(CompileError::new(
            span,
            format!("unknown function '{name}'"),
        ))
    }

    pub(super) fn check_ptr_of_builtin(
        &mut self,
        arg: &Expr,
        is_var: bool,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let mut ast_steps: Vec<AssignStep> = Vec::new();
        let mut cur = arg;
        let base_root = loop {
            let cur_span = cur.span;
            match &cur.kind {
                ExprKind::Ident(base) => break AssignRoot::Ident(base.clone()),
                ExprKind::Unary {
                    op: UnaryOp::Deref,
                    expr: ptr,
                } => break AssignRoot::Deref(ptr.clone()),
                ExprKind::MemberAccess { target, member } => {
                    ast_steps.push(AssignStep::Field(member.clone(), cur_span));
                    cur = target;
                }
                ExprKind::Index { target, index } => {
                    ast_steps.push(AssignStep::Index((**index).clone(), cur_span));
                    cur = target;
                }
                _ => {
                    return Err(CompileError::new(
                        arg.span,
                        "`ptr_of`/`var_ptr_of` argument must be an addressable variable, field, or vector element",
                    ));
                }
            }
        };
        ast_steps.reverse();
        let target = AssignTarget {
            root: base_root,
            steps: ast_steps,
            span: arg.span,
        };
        let (place, path_opt, is_fully_var, can_mutate_interior, label_name) =
            self.resolve_assign_place(&target)?;
        if let Some(ref p) = path_opt {
            if is_var {
                self.check_exclusive_borrow(p, arg.span, "take `var_ptr_of`")?;
            } else {
                self.check_shared_borrow(p, arg.span)?;
            }
        }
        if let TypedPlaceRoot::Var { id, is_global } = &place.root {
            if !*is_global && !self.init.must_live.contains(id) {
                return Err(CompileError::new(
                    arg.span,
                    format!("variable '{label_name}' used before initialization or after move"),
                ));
            }
        }
        let ptr_mut_ok = if place.steps.is_empty() {
            is_fully_var
        } else {
            can_mutate_interior
        };
        if is_var && !ptr_mut_ok {
            return Err(CompileError::new(
                arg.span,
                "cannot take mutable `var_ptr_of` to immutable `val` variable or field",
            ));
        }
        if matches!(place.ty, Type::Slice(_)) {
            return Err(CompileError::new(
                span,
                "cannot take the address of a borrowed variadic slice",
            ));
        }
        let pid = self.checker.types.intern_ptr(place.ty, is_var, false);
        Ok(TypedExpr {
            kind: TypedExprKind::PtrOf { place },
            ty: Type::Ptr(pid),
            span,
        })
    }

    pub(super) fn check_select3_builtin(
        &mut self,
        args: &[Expr],
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if args.len() != 4 {
            return Err(CompileError::new(
                span,
                format!(
                    "`select3` expects 4 arguments (mask, neg, zero, pos), found {}",
                    args.len()
                ),
            ));
        }
        let mask = self.check_expr(&args[0], None)?;
        let Type::Vec(mvid) = mask.ty else {
            return Err(CompileError::new(
                args[0].span,
                format!(
                    "`select3` mask must be `vec<trit, N>`, found `{}`",
                    self.checker.types.type_name(mask.ty)
                ),
            ));
        };
        let mdef = self.checker.types.vecs[mvid.0].clone();
        if mdef.elem != Type::Trit {
            return Err(CompileError::new(
                args[0].span,
                format!(
                    "`select3` mask must have element type `trit`, found `{}`",
                    self.checker.types.type_name(mask.ty)
                ),
            ));
        }
        let cand_hint = match hint {
            Some(Type::Vec(hvid)) if self.checker.types.vecs[hvid.0].len == mdef.len => {
                Some(Type::Vec(hvid))
            }
            _ => None,
        };
        let neg = self.check_expr(&args[1], cand_hint)?;
        let Type::Vec(vid) = neg.ty else {
            return Err(CompileError::new(
                args[1].span,
                format!(
                    "`select3` candidates must be vectors matching length {}, found `{}`",
                    mdef.len,
                    self.checker.types.type_name(neg.ty)
                ),
            ));
        };
        if self.checker.types.vecs[vid.0].len != mdef.len {
            return Err(CompileError::new(
                args[1].span,
                format!(
                    "`select3` length mismatch: mask has length {}, found `{}`",
                    mdef.len,
                    self.checker.types.type_name(neg.ty)
                ),
            ));
        }
        let zero = self.check_expr(&args[2], Some(neg.ty))?;
        let pos = self.check_expr(&args[3], Some(neg.ty))?;
        if zero.ty != neg.ty {
            return Err(CompileError::new(
                args[2].span,
                format!(
                    "`select3` third candidate type mismatch: expected `{}`, found `{}`",
                    self.checker.types.type_name(neg.ty),
                    self.checker.types.type_name(zero.ty)
                ),
            ));
        }
        if pos.ty != neg.ty {
            return Err(CompileError::new(
                args[3].span,
                format!(
                    "`select3` fourth candidate type mismatch: expected `{}`, found `{}`",
                    self.checker.types.type_name(neg.ty),
                    self.checker.types.type_name(pos.ty)
                ),
            ));
        }
        Ok(TypedExpr {
            kind: TypedExprKind::VecSelect3 {
                mask: Box::new(mask),
                neg: Box::new(neg),
                zero: Box::new(zero),
                pos: Box::new(pos),
                vec_id: vid,
            },
            ty: Type::Vec(vid),
            span,
        })
    }
}
