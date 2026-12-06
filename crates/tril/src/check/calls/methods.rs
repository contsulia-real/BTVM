use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(in crate::check) fn check_method_call_on_receiver(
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
        if let Some(inclusive) = self.checker.types.is_range_type(recv_typed.ty) {
            let builtin = match method {
                "contains" => Some((RangeOp::Contains, Type::Bool, true)),
                "is_empty" => Some((RangeOp::IsEmpty, Type::Bool, false)),
                "len" => Some((RangeOp::Len, Type::I27, false)),
                _ => None,
            };
            if let Some((op, ty, takes_val)) = builtin {
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "built-in range method `.{method}` does not take generic parameters"
                        ),
                    ));
                }
                if (is_infix && !takes_val) || explicit_args.len() != usize::from(takes_val) {
                    return Err(CompileError::new(
                        span,
                        format!("invalid arguments to range method `.{method}`"),
                    ));
                }
                let mut args = vec![recv_typed];
                if takes_val {
                    let v0 = self.check_expr(&explicit_args[0], Some(Type::I27))?;
                    args.push(self.coerce_to(v0, Type::I27, explicit_args[0].span)?);
                }
                return Ok(TypedExpr {
                    kind: TypedExprKind::RangeOp {
                        op,
                        inclusive,
                        args,
                    },
                    ty,
                    span,
                });
            }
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
        if let Type::Vec(vid) = recv_typed.ty
            && let Some(builtin) = self.check_vec_builtin_method(
                recv_typed.clone(),
                vid,
                method,
                explicit_args,
                span,
                is_infix,
            )?
        {
            if !generics.is_empty() {
                return Err(CompileError::new(
                    span,
                    format!("built-in method `vec.{method}` does not take generic parameters"),
                ));
            }
            return Ok(builtin);
        }
        if matches!(recv_typed.ty, Type::List(_))
            && let Some(builtin) = self.check_list_builtin_method(
                recv_typed.clone(),
                recv_is_move,
                method,
                explicit_args,
                span,
                is_infix,
            )?
        {
            if !generics.is_empty() {
                return Err(CompileError::new(
                    span,
                    format!("built-in method `list.{method}` does not take generic parameters"),
                ));
            }
            return Ok(builtin);
        }
        if let Type::Ptr(pid) = recv_typed.ty
            && let Some(builtin) = self.check_ptr_builtin_method(
                recv_typed.clone(),
                pid,
                method,
                explicit_args,
                span,
                is_infix,
            )?
        {
            if !generics.is_empty() {
                return Err(CompileError::new(
                    span,
                    format!("built-in method `ptr.{method}` does not take generic parameters"),
                ));
            }
            return Ok(builtin);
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
                    let dummy_recv_tr = TypeRef::simple(st_decl.name.clone(), mdecl.span);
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
                    let dummy_recv_tr = TypeRef::named(
                        vec![st_decl.name.clone()],
                        st_decl
                            .generics
                            .iter()
                            .map(|gp| {
                                let (gn, gs) = generic_param_name(gp);
                                TypeArg::Type(TypeRef::simple(gn.to_string(), gs))
                            })
                            .collect(),
                        mdecl.span,
                    );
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

        if generics.is_empty()
            && let Some(binding) = self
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

        if generics.is_empty()
            && !is_infix
            && let Type::Struct(sid) = recv_typed.ty
        {
            let sdef = &self.checker.types.structs[sid.0];
            if let Some((fidx, fdef)) = sdef
                .fields
                .iter()
                .enumerate()
                .find(|(_, f)| f.name == method)
                .map(|(i, f)| (i, f.clone()))
                && let Type::Func(ftid, is_var) = fdef.ty
            {
                if !fdef.is_pub && sdef.owner_mod != self.scope.mod_id {
                    return Err(CompileError::new(
                        span,
                        format!("field '{method}' of struct '{}' is private", sdef.name),
                    ));
                }
                let field_expr = TypedExpr {
                    kind: TypedExprKind::FieldAccess {
                        base: Box::new(recv_typed),
                        field_idx: fidx,
                        offset_trits: fdef.offset_trits,
                    },
                    ty: fdef.ty,
                    span,
                };
                return self.check_closure_call_on_typed(
                    field_expr,
                    ftid,
                    is_var,
                    explicit_args,
                    span,
                );
            }
        }

        Err(CompileError::new(
            span,
            format!(
                "type `{}` has no method '{method}'",
                self.checker.types.type_name(recv_typed.ty)
            ),
        ))
    }
}
