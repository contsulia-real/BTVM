use super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(super) fn check_enum_variant_ctor(
        &mut self,
        eid: EnumId,
        tname: &str,
        member: &str,
        generics: &[TypeArg],
        args: &[Expr],
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if !generics.is_empty() {
            return Err(CompileError::new(
                span,
                format!(
                    "enum variant `{tname}.{member}` does not take method-level generic parameters"
                ),
            ));
        }
        let vdef = self.checker.types.enums[eid.0]
            .variants
            .iter()
            .enumerate()
            .find(|(_, v)| v.name == member)
            .map(|(idx, v)| (idx, v.clone()));
        let Some((vidx, vdef)) = vdef else {
            return Err(CompileError::new(
                span,
                format!("enum '{tname}' has no variant '{member}'"),
            ));
        };
        if args.len() != vdef.fields.len() {
            return Err(CompileError::new(
                span,
                format!(
                    "variant '{tname}.{member}' expects {} argument(s), found {}",
                    vdef.fields.len(),
                    args.len()
                ),
            ));
        }
        let mut typed_args = Vec::with_capacity(args.len());
        for (a, fdef) in args.iter().zip(&vdef.fields) {
            let checked = self.check_expr_consume(a, Some(fdef.ty))?;
            let coerced = self.coerce_to(checked, fdef.ty, a.span)?;
            self.hold_expr_borrows(&coerced);
            typed_args.push((fdef.offset_trits, coerced));
        }
        Ok(TypedExpr {
            kind: TypedExprKind::EnumConstruct {
                enum_id: eid,
                variant_idx: vidx,
                args: typed_args,
            },
            ty: Type::Enum(eid),
            span,
        })
    }

    pub(super) fn validate_move_self_receiver(
        &self,
        recv: &TypedExpr,
        span: Span,
    ) -> Result<(), CompileError> {
        if self.checker.types.is_move(recv.ty)
            && matches!(
                recv.kind,
                TypedExprKind::Var { .. }
                    | TypedExprKind::FieldAccess { .. }
                    | TypedExprKind::Index { .. }
                    | TypedExprKind::SliceIndex { .. }
                    | TypedExprKind::ListIndex { .. }
                    | TypedExprKind::Deref { .. }
            )
        {
            return Err(CompileError::new(
                span,
                format!(
                    "method consumes `move self` of non-Copy type `{}`; write `(move ...)`",
                    self.checker.types.type_name(recv.ty)
                ),
            ));
        }
        Ok(())
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_generic_call_inferred<F>(
        &mut self,
        display_name: &str,
        def_mod: ModuleId,
        generic_params: &[GenericParam],
        self_param: Option<(SelfParam, &TypeRef)>,
        params: &[Param],
        return_type: &TypeRef,
        pre_subst: SubstEnv,
        explicit_type_args: &[TypeArg],
        arg_exprs: &[&Expr],
        prechecked_recv: Option<(&Expr, TypedExpr)>,
        hint: Option<Type>,
        span: Span,
        instantiate_fn: F,
    ) -> Result<TypedExpr, CompileError>
    where
        F: FnOnce(&mut Checker<'ast>, Vec<MonoArg>, Span) -> Result<FuncSig, CompileError>,
    {
        if self.in_global_init {
            return Err(CompileError::new(
                span,
                "function calls are not allowed in global initializers",
            ));
        }
        let is_variadic = params.last().is_some_and(|p| p.is_variadic);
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

        if !explicit_type_args.is_empty() || generic_params.is_empty() {
            let mono_args = if explicit_type_args.is_empty() {
                Vec::new()
            } else {
                resolve_mono_args(
                    generic_params,
                    def_mod,
                    explicit_type_args,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
                    span,
                )?
            };
            let sig = instantiate_fn(self.checker, mono_args, span)?;
            let mut all_args =
                Vec::with_capacity(arg_exprs.len() + usize::from(prechecked_recv.is_some()));
            if let Some((re, _)) = prechecked_recv {
                all_args.push(re);
            }
            all_args.extend_from_slice(arg_exprs);
            return self.check_call_with_args(
                &sig,
                display_name,
                &all_args,
                prechecked_recv.map(|(_, rt)| rt),
                span,
            );
        }

        let mut infer_subst = pre_subst.clone();
        let mut expandable: HashSet<String> = HashSet::new();
        if let (Some((sp, recv_tr)), Some((_, recv_typed))) = (self_param, &prechecked_recv) {
            unify_type_ref(
                recv_tr,
                recv_typed.ty,
                def_mod,
                self.all_scopes,
                generic_params,
                &mut infer_subst,
                &mut expandable,
                self.checker,
                sp != SelfParam::Var,
                recv_typed.span,
            )?;
        }

        let hint_subst_opt = if let Some(h) = hint {
            let mut trial = infer_subst.clone();
            let mut trial_exp = HashSet::new();
            let _ = unify_type_ref(
                return_type,
                h,
                def_mod,
                self.all_scopes,
                generic_params,
                &mut trial,
                &mut trial_exp,
                self.checker,
                false,
                span,
            );
            Some(trial)
        } else {
            None
        };

        let mut arg_paths: Vec<(usize, bool, PlacePath)> = Vec::new();
        let saved_borrows = self.active_borrows.len();
        let mut recv_checked_opt: Option<TypedExpr> = None;
        let mut checked_explicit: Vec<TypedExpr> = Vec::with_capacity(arg_exprs.len());
        let arg_offset = usize::from(prechecked_recv.is_some());
        let mut packed = None;

        let args_res: Result<(), CompileError> = (|| {
            if let (Some((sp, _)), Some((recv_ast, recv_typed))) = (self_param, prechecked_recv) {
                match sp {
                    SelfParam::Var => {
                        let p_opt = self.validate_mutable_lvalue_from_typed(&recv_typed)?;
                        if let Some(path) = p_opt {
                            arg_paths.push((0, true, path.clone()));
                            self.active_borrows.push(ActiveBorrow {
                                source: ActiveSource::Place(path),
                                exclusive: false,
                                reason: "mutable call argument",
                                span: recv_ast.span,
                            });
                        }
                    }
                    SelfParam::Move => {
                        self.validate_move_self_receiver(&recv_typed, recv_ast.span)?;
                        if let TypedExprKind::Move { id } = recv_typed.kind {
                            arg_paths.push((
                                0,
                                true,
                                PlacePath {
                                    root: (id, false),
                                    steps: Vec::new(),
                                },
                            ));
                        }
                    }
                    SelfParam::Val => {
                        if matches!(unwrap_parens(recv_ast).kind, ExprKind::Move(_)) {
                            return Err(CompileError::new(
                                recv_ast.span,
                                "cannot pass `move` to borrowed `self` parameter",
                            ));
                        }
                        if let Some(path) = self.extract_path_from_typed_expr(&recv_typed) {
                            if self.checker.types.is_move(recv_typed.ty) {
                                self.active_borrows.push(ActiveBorrow {
                                    source: ActiveSource::Place(path.clone()),
                                    exclusive: false,
                                    reason: "borrowed call argument",
                                    span: recv_ast.span,
                                });
                            }
                            arg_paths.push((0, false, path));
                        }
                    }
                }
                self.hold_expr_borrows(&recv_typed);
                recv_checked_opt = Some(recv_typed);
            }

            for (idx, (p, arg)) in params[..fixed].iter().zip(arg_exprs).enumerate() {
                let p_hint = try_resolve_type_partial(
                    &p.ty,
                    def_mod,
                    self.all_scopes,
                    self.checker,
                    &infer_subst,
                )
                .or_else(|| {
                    hint_subst_opt.as_ref().and_then(|hs| {
                        try_resolve_type_partial(&p.ty, def_mod, self.all_scopes, self.checker, hs)
                    })
                });
                match p.mode {
                    ParamMode::Var => {
                        let (path_opt, typed) = self.check_mutable_lvalue_arg(arg)?;
                        unify_type_ref(
                            &p.ty,
                            typed.ty,
                            def_mod,
                            self.all_scopes,
                            generic_params,
                            &mut infer_subst,
                            &mut expandable,
                            self.checker,
                            false,
                            arg.span,
                        )?;
                        if let Some(path) = path_opt {
                            arg_paths.push((idx + arg_offset, true, path.clone()));
                            self.active_borrows.push(ActiveBorrow {
                                source: ActiveSource::Place(path),
                                exclusive: false,
                                reason: "mutable call argument",
                                span: arg.span,
                            });
                        }
                        self.hold_expr_borrows(&typed);
                        checked_explicit.push(typed);
                    }
                    ParamMode::Move => {
                        let checked = self.check_expr_consume(arg, p_hint)?;
                        unify_type_ref(
                            &p.ty,
                            checked.ty,
                            def_mod,
                            self.all_scopes,
                            generic_params,
                            &mut infer_subst,
                            &mut expandable,
                            self.checker,
                            true,
                            arg.span,
                        )?;
                        if let TypedExprKind::Move { id } = checked.kind {
                            arg_paths.push((
                                idx + arg_offset,
                                true,
                                PlacePath {
                                    root: (id, false),
                                    steps: Vec::new(),
                                },
                            ));
                        }
                        self.hold_expr_borrows(&checked);
                        checked_explicit.push(checked);
                    }
                    ParamMode::Val => {
                        let checked = self.check_expr(arg, p_hint)?;
                        unify_type_ref(
                            &p.ty,
                            checked.ty,
                            def_mod,
                            self.all_scopes,
                            generic_params,
                            &mut infer_subst,
                            &mut expandable,
                            self.checker,
                            true,
                            arg.span,
                        )?;
                        if let Some(path) = self.extract_path_from_typed_expr(&checked) {
                            if self.checker.types.is_move(checked.ty) {
                                self.active_borrows.push(ActiveBorrow {
                                    source: ActiveSource::Place(path.clone()),
                                    exclusive: false,
                                    reason: "borrowed call argument",
                                    span: arg.span,
                                });
                            }
                            arg_paths.push((idx + arg_offset, false, path));
                        }
                        self.hold_expr_borrows(&checked);
                        checked_explicit.push(checked);
                    }
                }
            }
            if is_variadic {
                let param = &params[fixed];
                let tail = &arg_exprs[fixed..];
                let exclusive = arg_paths
                    .iter()
                    .filter(|p| p.1)
                    .map(|p| &p.2)
                    .collect::<Vec<_>>();
                let resolve_tail_hint = |checker: &mut Checker<'ast>, subst: &SubstEnv| {
                    try_resolve_type_partial(&param.ty, def_mod, self.all_scopes, checker, subst)
                        .or_else(|| {
                            hint_subst_opt.as_ref().and_then(|hs| {
                                try_resolve_type_partial(
                                    &param.ty,
                                    def_mod,
                                    self.all_scopes,
                                    checker,
                                    hs,
                                )
                            })
                        })
                };
                if tail.is_empty() {
                    let elem = resolve_tail_hint(self.checker, &infer_subst).ok_or_else(|| {
                        CompileError::new(
                            span,
                            "cannot infer variadic element type from empty argument list",
                        )
                    })?;
                    let sid = self.checker.types.intern_slice(elem);
                    packed = Some(self.check_variadic_args(sid, tail, None, &exclusive, span)?);
                } else if matches!(tail, [arg] if matches!(&arg.kind, ExprKind::Spread(_))) {
                    let arg = tail[0];
                    let ExprKind::Spread(inner) = &arg.kind else {
                        unreachable!();
                    };
                    let value = self.check_expr(inner, None)?;
                    let actual = self.spread_element(&value)?;
                    unify_type_ref(
                        &param.ty,
                        actual,
                        def_mod,
                        self.all_scopes,
                        generic_params,
                        &mut infer_subst,
                        &mut expandable,
                        self.checker,
                        false,
                        arg.span,
                    )?;
                    let elem = resolve_type(
                        &param.ty,
                        def_mod,
                        self.all_scopes,
                        self.checker,
                        &infer_subst,
                        true,
                        self.mono_depth,
                    )?;
                    let sid = self.checker.types.intern_slice(elem);
                    packed =
                        Some(self.check_variadic_args(sid, tail, Some(value), &exclusive, span)?);
                } else {
                    let mut checked_tail = Vec::with_capacity(tail.len());
                    for arg in tail {
                        if matches!(arg.kind, ExprKind::Spread(_)) {
                            return Err(CompileError::new(
                                arg.span,
                                "spread cannot be mixed with other variadic arguments",
                            ));
                        }
                        let arg_hint = resolve_tail_hint(self.checker, &infer_subst);
                        let value = self.check_expr(arg, arg_hint)?;
                        unify_type_ref(
                            &param.ty,
                            value.ty,
                            def_mod,
                            self.all_scopes,
                            generic_params,
                            &mut infer_subst,
                            &mut expandable,
                            self.checker,
                            true,
                            arg.span,
                        )?;
                        if self.checker.types.is_move(value.ty)
                            || matches!(value.ty, Type::IfaceView(..))
                        {
                            self.borrow_variadic_place(&value, &exclusive)?;
                        }
                        self.hold_expr_borrows(&value);
                        checked_tail.push(value);
                    }
                    let elem = resolve_type(
                        &param.ty,
                        def_mod,
                        self.all_scopes,
                        self.checker,
                        &infer_subst,
                        true,
                        self.mono_depth,
                    )?;
                    let sid = self.checker.types.intern_slice(elem);
                    let mut elems = Vec::with_capacity(checked_tail.len());
                    let elem_needs_borrow =
                        self.checker.types.is_move(elem) || matches!(elem, Type::IfaceView(..));
                    for (value, arg) in checked_tail.into_iter().zip(tail) {
                        if elem_needs_borrow
                            && !(self.checker.types.is_move(value.ty)
                                || matches!(value.ty, Type::IfaceView(..)))
                        {
                            self.borrow_variadic_place(&value, &exclusive)?;
                        }
                        let coerced = if let Type::IfaceView(iface, false) = elem {
                            self.check_iface_cast(value, iface, false, arg.span)?
                        } else {
                            self.coerce_to(value, elem, arg.span)?
                        };
                        self.hold_expr_borrows(&coerced);
                        elems.push(coerced);
                    }
                    if !elems.is_empty() && self.checker.types.width_trits(elem) != 0 {
                        let len = u32::try_from(elems.len()).map_err(|_| {
                            CompileError::new(span, "variadic argument count exceeds u32")
                        })?;
                        self.checker
                            .types
                            .intern_vec_checked(elem, len)
                            .map_err(|m| CompileError::new(span, m))?;
                    }
                    packed = Some(TypedExpr {
                        kind: TypedExprKind::MakeSlice {
                            elems,
                            slice_id: sid,
                        },
                        ty: Type::Slice(sid),
                        span,
                    });
                }
            }
            Ok(())
        })();
        self.active_borrows.truncate(saved_borrows);
        args_res?;

        if let Some(h) = hint {
            let has_unbound = generic_params.iter().any(|gp| match gp {
                GenericParam::Type { name, .. } => !infer_subst.types.contains_key(name),
                GenericParam::Const { name, .. } => !infer_subst.consts.contains_key(name),
            });
            if has_unbound {
                let mut ret_subst = pre_subst;
                let mut ret_exp = HashSet::new();
                if unify_type_ref(
                    return_type,
                    h,
                    def_mod,
                    self.all_scopes,
                    generic_params,
                    &mut ret_subst,
                    &mut ret_exp,
                    self.checker,
                    false,
                    span,
                )
                .is_ok()
                {
                    for (k, v) in ret_subst.types {
                        infer_subst.types.entry(k).or_insert(v);
                    }
                    for (k, v) in ret_subst.consts {
                        infer_subst.consts.entry(k).or_insert(v);
                    }
                }
            }
        }

        let mut mono_args = Vec::with_capacity(generic_params.len());
        for gp in generic_params {
            match gp {
                GenericParam::Type { name, .. } => {
                    let Some(&ty) = infer_subst.types.get(name) else {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "cannot infer generic type parameter `{name}` for '{display_name}'; specify `<...>` explicitly"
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
                                "cannot infer const generic parameter `{name}` for '{display_name}'; specify `<...>` explicitly"
                            ),
                        ));
                    };
                    mono_args.push(MonoArg::Const(val));
                }
            }
        }

        let sig = instantiate_fn(self.checker, mono_args, span)?;

        for a in 0..arg_paths.len() {
            for b in (a + 1)..arg_paths.len() {
                if (arg_paths[a].1 || arg_paths[b].1)
                    && paths_overlap(&arg_paths[a].2, &arg_paths[b].2)
                {
                    return Err(CompileError::new(
                        span,
                        "cannot pass overlapping mutable `var` or `move` arguments to the same call",
                    ));
                }
            }
        }

        let mut final_args = Vec::with_capacity(sig.params.len());
        let mut all_checked = Vec::with_capacity(sig.params.len());
        let mut all_spans = Vec::with_capacity(sig.params.len());
        if let Some(rc) = recv_checked_opt {
            all_spans.push(rc.span);
            all_checked.push(rc);
        }
        for (ce, ast_e) in checked_explicit.into_iter().zip(arg_exprs) {
            all_spans.push(ast_e.span);
            all_checked.push(ce);
        }

        for ((checked, arg_span), (pmode, _, pty)) in
            all_checked.into_iter().zip(all_spans).zip(&sig.params)
        {
            if *pmode == ParamMode::Var {
                if checked.ty != *pty {
                    return Err(CompileError::new(
                        arg_span,
                        format!(
                            "`var` parameter prohibits implicit widening: expected `{}`, found `{}`",
                            self.checker.types.type_name(*pty),
                            self.checker.types.type_name(checked.ty)
                        ),
                    ));
                }
                final_args.push(checked);
            } else {
                final_args.push(self.coerce_to(checked, *pty, arg_span)?);
            }
        }

        final_args.extend(packed);
        self.propagate_var_argument_borrows(Some(sig.id), &sig.params, &final_args, span)?;
        Ok(TypedExpr {
            kind: TypedExprKind::Call {
                func: sig.id,
                args: final_args,
            },
            ty: sig.return_type,
            span,
        })
    }
}
