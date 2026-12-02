use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(in crate::check) fn is_untyped_literal(expr: &Expr) -> bool {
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

    pub(in crate::check) fn needs_type_hint(expr: &Expr) -> bool {
        Self::is_untyped_literal(expr)
            || matches!(&expr.kind, ExprKind::VecLit(_) | ExprKind::VecRepeat { .. })
    }

    pub(in crate::check) fn check_mutable_lvalue_arg(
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

    pub(in crate::check) fn extract_path_from_typed_expr(
        &self,
        expr: &TypedExpr,
    ) -> Option<PlacePath> {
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

    pub(in crate::check) fn is_slice_element(expr: &TypedExpr) -> bool {
        match &expr.kind {
            TypedExprKind::SliceIndex { .. } => true,
            TypedExprKind::FieldAccess { base, .. }
            | TypedExprKind::ListIndex { target: base, .. }
            | TypedExprKind::Index { target: base, .. } => Self::is_slice_element(base),
            _ => false,
        }
    }

    pub(in crate::check) fn validate_mutable_lvalue_from_typed(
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
    pub(in crate::check) fn check_call_with_args(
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
    pub(in crate::check) fn check_call_args(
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

    pub(in crate::check) fn spread_element(
        &self,
        source: &TypedExpr,
    ) -> Result<Type, CompileError> {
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

    pub(in crate::check) fn borrow_variadic_place(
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
    pub(in crate::check) fn check_variadic_args(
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
}
