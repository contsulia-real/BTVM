use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(in crate::check) fn check_member_call_expr(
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
}
