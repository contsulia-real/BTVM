use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(in crate::check) fn check_match(
        &mut self,
        m: &MatchNode,
        as_expr: bool,
        hint: Option<Type>,
    ) -> Result<(TypedExpr, bool, Vec<TypedMatchArm>, Option<Type>), CompileError> {
        let scr_is_move = matches!(unwrap_parens(&m.scrutinee).kind, ExprKind::Move(_));
        let scr = if scr_is_move {
            self.check_expr_consume(&m.scrutinee, None)?
        } else {
            self.check_expr(&m.scrutinee, None)?
        };
        if scr.ty == Type::Unit {
            return Err(CompileError::new(
                m.scrutinee.span,
                "cannot `match` on `unit` expression",
            ));
        }
        let consumes_scrutinee = !matches!(
            scr.kind,
            TypedExprKind::Var { .. }
                | TypedExprKind::FieldAccess { .. }
                | TypedExprKind::Index { .. }
                | TypedExprKind::Deref { .. }
        );

        let mut seen_trit = [false; 3];
        let mut seen_bool = [false; 2];
        let mut seen_ints: HashSet<i64> = HashSet::new();
        let mut seen_variants: Vec<bool> = match scr.ty {
            Type::Enum(eid) => vec![false; self.checker.types.enums[eid.0].variants.len()],
            _ => Vec::new(),
        };
        let mut saw_wildcard = false;
        let mut has_non_exhaustive_pat = false;

        let after_scr_init = self.init.clone();
        let after_scr_reach = self.reachable;
        let mut reachable_inits: Vec<InitState> = Vec::new();
        let mut result_ty: Option<Type> = None;
        let mut typed_arms = Vec::with_capacity(m.arms.len());
        let mut arm_diverged = Vec::with_capacity(m.arms.len());

        for arm in &m.arms {
            if saw_wildcard {
                return Err(CompileError::new(
                    arm.span,
                    "unreachable match arm after `_` wildcard",
                ));
            }
            self.init = after_scr_init.clone();
            self.reachable = after_scr_reach;

            self.local_scopes.push(HashMap::new());
            self.func_scopes.push(HashMap::new());
            let mut pat_owned_locals: Vec<VarId> = Vec::new();

            let normalized;
            let pattern = match &arm.pattern {
                Pattern::Name { name, span }
                    if matches!(name.as_str(), "Ok" | "Err")
                        && matches!(scr.ty,Type::Enum(id) if self.checker.types.result_types(id).is_some()) =>
                {
                    normalized = Pattern::Path {
                        path: vec![name.clone()],
                        generics: Vec::new(),
                        bindings: vec![],
                        has_parens: false,
                        span: *span,
                    };
                    &normalized
                }
                p => p,
            };
            let pat_res: Result<TypedPattern, CompileError> = (|| match pattern {
                Pattern::Wildcard(_) => {
                    saw_wildcard = true;
                    Ok(TypedPattern::Wildcard)
                }
                Pattern::BoolLit { value, span } => {
                    if scr.ty != Type::Bool {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "bool pattern incompatible with scrutinee type `{}`",
                                self.checker.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    let idx = usize::from(*value);
                    if seen_bool[idx] {
                        return Err(CompileError::new(*span, "duplicate bool match arm"));
                    }
                    seen_bool[idx] = true;
                    Ok(TypedPattern::Bool(*value))
                }
                Pattern::TritLit {
                    raw,
                    single_trit,
                    span,
                } => {
                    if *single_trit && scr.ty == Type::Trit {
                        let val = match raw.as_str() {
                            "-" => -1,
                            "0" => 0,
                            "+" => 1,
                            _ => unreachable!(),
                        };
                        let idx = (val + 1) as usize;
                        if seen_trit[idx] {
                            return Err(CompileError::new(*span, "duplicate trit match arm"));
                        }
                        seen_trit[idx] = true;
                        Ok(TypedPattern::Trit(val))
                    } else if scr.ty.is_int() {
                        let val = parse_bt_digits(raw).ok_or_else(|| {
                            CompileError::new(*span, "balanced ternary literal out of range")
                        })?;
                        let (lo, hi) = scr.ty.int_bounds().unwrap();
                        if !(lo..=hi).contains(&val) {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "pattern `0t{raw}` out of range for `{}`",
                                    self.checker.types.type_name(scr.ty)
                                ),
                            ));
                        }
                        let v = val as i64;
                        if !seen_ints.insert(v) {
                            return Err(CompileError::new(
                                *span,
                                "duplicate integer match pattern",
                            ));
                        }
                        Ok(TypedPattern::Int(v))
                    } else {
                        Err(CompileError::new(
                            *span,
                            format!(
                                "balanced ternary pattern incompatible with `{}`",
                                self.checker.types.type_name(scr.ty)
                            ),
                        ))
                    }
                }
                Pattern::IntLit {
                    negative,
                    raw,
                    span,
                } => {
                    if !scr.ty.is_int() {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "integer pattern incompatible with scrutinee type `{}`",
                                self.checker.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    let mag = raw
                        .parse::<i128>()
                        .map_err(|_| CompileError::new(*span, "integer literal exceeds i128"))?;
                    let val = if *negative { -mag } else { mag };
                    let (lo, hi) = scr.ty.int_bounds().unwrap();
                    if !(lo..=hi).contains(&val) {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "integer pattern {val} out of range for `{}`",
                                self.checker.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    if scr.ty == Type::Trit {
                        let v = val as i8;
                        let idx = (v + 1) as usize;
                        if seen_trit[idx] {
                            return Err(CompileError::new(*span, "duplicate trit match arm"));
                        }
                        seen_trit[idx] = true;
                        Ok(TypedPattern::Trit(v))
                    } else {
                        let v = val as i64;
                        if !seen_ints.insert(v) {
                            return Err(CompileError::new(
                                *span,
                                "duplicate integer match pattern",
                            ));
                        }
                        Ok(TypedPattern::Int(v))
                    }
                }
                Pattern::Name { name, span } => {
                    has_non_exhaustive_pat = true;
                    if let Some(sig) = self.lookup_func(name, *span)? {
                        if self.in_global_init {
                            return Err(CompileError::new(
                                *span,
                                "predicate match patterns are not allowed in global initializers",
                            ));
                        }
                        if sig.params.len() != 1
                            || sig.params[0].0 != ParamMode::Val
                            || sig.return_type != Type::Bool
                            || !self
                                .checker
                                .types
                                .can_implicit_widen(scr.ty, sig.params[0].2)
                        {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "predicate function '{name}' must take 1 `val` parameter compatible with `{}` and return `bool`",
                                    self.checker.types.type_name(scr.ty)
                                ),
                            ));
                        }
                        return Ok(TypedPattern::Predicate {
                            func: sig.id,
                            widen_to: sig.params[0].2,
                        });
                    }
                    if let Some(entry) = self
                        .lookup_local_only(name)
                        .cloned()
                        .or(self.lookup_global(name, *span)?)
                    {
                        if entry.is_var {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "match pattern variable '{name}' must be an immutable `val`"
                                ),
                            ));
                        }
                        if !entry.is_global && !self.init.must_live.contains(&entry.id) {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "constant '{name}' may be uninitialized or moved in match pattern"
                                ),
                            ));
                        }
                        let eq_ok = if entry.ty == scr.ty {
                            match scr.ty {
                                Type::Enum(eid) => self.checker.types.is_unit_only_enum(eid),
                                Type::Struct(_) => false,
                                _ => true,
                            }
                        } else {
                            scr.ty.is_int()
                                && entry.ty.is_int()
                                && scr.ty.unify_numeric(entry.ty).is_some()
                        };
                        if !eq_ok {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "constant '{name}' of type `{}` cannot match `{}`",
                                    self.checker.types.type_name(entry.ty),
                                    self.checker.types.type_name(scr.ty)
                                ),
                            ));
                        }
                        return Ok(TypedPattern::ConstVar {
                            id: entry.id,
                            is_global: entry.is_global,
                            ty: entry.ty,
                        });
                    }
                    Err(CompileError::new(
                        *span,
                        format!("unknown constant or predicate '{name}' in match pattern"),
                    ))
                }
                Pattern::Path {
                    path,
                    generics,
                    bindings,
                    has_parens,
                    span,
                } => {
                    if *has_parens && bindings.is_empty() {
                        return Err(CompileError::new(
                            *span,
                            "unit enum variant pattern must omit '()'",
                        ));
                    }
                    // Could be qualified constant/predicate (no parens) or enum variant path!
                    if !*has_parens
                        && generics.is_empty()
                        && path.len() >= 2
                        && let Ok(mod_id) = resolve_module_path(
                            self.scope,
                            self.all_scopes,
                            &path[..path.len() - 1],
                            *span,
                        )
                    {
                        let sym = path.last().unwrap();
                        let tscope = &self.all_scopes[mod_id.0];
                        if let Some(gb) = tscope.export_globals.get(sym) {
                            has_non_exhaustive_pat = true;
                            let entry = gb.resolve(*span)?;
                            if entry.is_var {
                                return Err(CompileError::new(
                                    *span,
                                    format!(
                                        "match pattern global '{}' must be an immutable `val`",
                                        path.join(".")
                                    ),
                                ));
                            }
                            return Ok(TypedPattern::ConstVar {
                                id: entry.id,
                                is_global: true,
                                ty: entry.ty,
                            });
                        }
                        if let Some(fb) = tscope.export_funcs.get(sym) {
                            has_non_exhaustive_pat = true;
                            if self.in_global_init {
                                return Err(CompileError::new(
                                    *span,
                                    "predicate match patterns are not allowed in global initializers",
                                ));
                            }
                            let sig = fb.resolve(*span)?;
                            if sig.params.len() != 1
                                || sig.params[0].0 != ParamMode::Val
                                || sig.return_type != Type::Bool
                                || !self
                                    .checker
                                    .types
                                    .can_implicit_widen(scr.ty, sig.params[0].2)
                            {
                                return Err(CompileError::new(
                                    *span,
                                    format!(
                                        "predicate function '{}' must take 1 `val` parameter compatible with `{}` and return `bool`",
                                        path.join("."),
                                        self.checker.types.type_name(scr.ty)
                                    ),
                                ));
                            }
                            return Ok(TypedPattern::Predicate {
                                func: sig.id,
                                widen_to: sig.params[0].2,
                            });
                        }
                    }

                    let enum_path = &path[..path.len() - 1];
                    let variant = path.last().unwrap();
                    let enum_ty = if !generics.is_empty() {
                        if enum_path.is_empty() {
                            return Err(CompileError::new(
                                *span,
                                "generic arguments on enum pattern require enum type name",
                            ));
                        }
                        resolve_type(
                            &TypeRef::named(enum_path.to_vec(), generics.clone(), *span),
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.checker,
                            &self.subst,
                            true,
                            self.mono_depth,
                        )?
                    } else if (enum_path.is_empty()
                        || (enum_path.len() == 1 && enum_path[0] == "Result"))
                        && matches!(scr.ty,Type::Enum(id) if self.checker.types.result_types(id).is_some())
                    {
                        scr.ty
                    } else if enum_path.is_empty() {
                        return Err(CompileError::new(
                            *span,
                            "unqualified variant requires a Result scrutinee",
                        ));
                    } else if let Ok(ty) = resolve_type_path(
                        enum_path,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        false,
                        *span,
                    ) {
                        ty
                    } else if let Ok(GenericTypeTemplate::Enum(geid)) = resolve_generic_type_path(
                        enum_path,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        *span,
                    ) {
                        if let Type::Enum(scr_eid) = scr.ty {
                            if self
                                .checker
                                .types
                                .enum_origin(scr_eid)
                                .is_some_and(|(id, _)| id == geid.0)
                            {
                                scr.ty
                            } else {
                                return Err(CompileError::new(
                                    *span,
                                    format!(
                                        "enum pattern `{}.{variant}` does not match scrutinee type `{}`",
                                        enum_path.join("."),
                                        self.checker.types.type_name(scr.ty)
                                    ),
                                ));
                            }
                        } else {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "enum pattern `{}.{variant}` does not match scrutinee type `{}`",
                                    enum_path.join("."),
                                    self.checker.types.type_name(scr.ty)
                                ),
                            ));
                        }
                    } else {
                        resolve_type_path(
                            enum_path,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            false,
                            *span,
                        )?
                    };
                    let Type::Enum(eid) = enum_ty else {
                        return Err(CompileError::new(
                            *span,
                            format!("`{}` is not an enum type", enum_path.join(".")),
                        ));
                    };
                    if Type::Enum(eid) != scr.ty {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "enum pattern `{}.{}` does not match scrutinee type `{}`",
                                enum_path.join("."),
                                variant,
                                self.checker.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    let vdef = self.checker.types.enums[eid.0]
                        .variants
                        .iter()
                        .enumerate()
                        .find(|(_, v)| &v.name == variant)
                        .map(|(idx, v)| (idx, v.clone()));
                    let Some((vidx, vdef)) = vdef else {
                        return Err(CompileError::new(
                            *span,
                            format!("enum '{}' has no variant '{variant}'", enum_path.join(".")),
                        ));
                    };
                    if seen_variants[vidx] {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "duplicate match arm for '{}.{variant}'",
                                enum_path.join(".")
                            ),
                        ));
                    }
                    seen_variants[vidx] = true;
                    if bindings.len() != vdef.fields.len() {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "variant '{}.{variant}' expects {} pattern bindings, found {}",
                                enum_path.join("."),
                                vdef.fields.len(),
                                bindings.len()
                            ),
                        ));
                    }
                    let mut typed_bindings = Vec::with_capacity(bindings.len());
                    for (b, fdef) in bindings.iter().zip(&vdef.fields) {
                        match b {
                            PatternBinding::Wildcard(_) => {
                                typed_bindings.push((fdef.offset_trits, None, fdef.ty));
                            }
                            PatternBinding::Ident(bname, bspan) => {
                                if self.in_global_init {
                                    return Err(CompileError::new(
                                        *bspan,
                                        "enum pattern bindings are not allowed in global initializers",
                                    ));
                                }
                                if self.checker.types.is_move(fdef.ty) && !consumes_scrutinee {
                                    return Err(CompileError::new(
                                        *bspan,
                                        format!(
                                            "cannot move non-Copy payload '{bname}' out of borrowed enum; use `match move ...` or `_`"
                                        ),
                                    ));
                                }
                                let bid = self.alloc_pattern_binding(bname, fdef.ty, *bspan)?;
                                if self.checker.types.contains_iface_view(fdef.ty) {
                                    let origins = self.expr_origins(&scr);
                                    Rc::make_mut(&mut self.init.borrows)
                                        .var_borrows
                                        .insert((bid, false).into(), origins);
                                }
                                if self.checker.types.needs_drop(fdef.ty) {
                                    pat_owned_locals.push(bid);
                                }
                                typed_bindings.push((fdef.offset_trits, Some(bid), fdef.ty));
                            }
                        }
                    }
                    Ok(TypedPattern::EnumVariant {
                        enum_id: eid,
                        variant_idx: vidx,
                        bindings: typed_bindings,
                    })
                }
            })();

            let typed_pat = match pat_res {
                Ok(p) => p,
                Err(e) => {
                    self.func_scopes.pop();
                    self.pop_borrow_scope();
                    return Err(e);
                }
            };

            if let TypedPattern::Predicate { func, .. } = &typed_pat {
                self.record_call_sources(
                    BorrowCall::Direct(*func),
                    std::iter::once(&scr),
                    arm.span,
                );
            }
            let body_res = match &arm.body {
                MatchBody::Expr(e) => {
                    if as_expr {
                        self.check_expr_consume(e, hint.or(result_ty))
                            .map(|checked| {
                                (
                                    TypedBlock {
                                        owned_locals: Vec::new(),
                                        stmts: Vec::new(),
                                    },
                                    Some(checked),
                                    e.span,
                                )
                            })
                    } else {
                        self.check_expr(e, None).map(|checked| {
                            (
                                TypedBlock {
                                    owned_locals: Vec::new(),
                                    stmts: vec![TypedStmt::Expr(checked)],
                                },
                                None,
                                e.span,
                            )
                        })
                    }
                }
                MatchBody::Block(b) => {
                    if as_expr {
                        self.check_value_block_ctx(b, hint.or(result_ty), true)
                            .map(|(tb, val)| {
                                let s = val.span;
                                (tb, Some(val), s)
                            })
                    } else {
                        self.check_block(b).map(|tb| (tb, None, b.span))
                    }
                }
            };

            self.func_scopes.pop();
            self.pop_borrow_scope();

            let (body, arm_res, arm_span) = body_res?;
            if as_expr {
                let checked = arm_res.as_ref().unwrap();
                self.validate_escape(
                    &self.expr_origins(checked),
                    self.local_scopes.len(),
                    checked.span,
                )?;
                if self.reachable {
                    result_ty = Some(match result_ty {
                        None => checked.ty,
                        Some(prev) => self
                            .checker
                            .types
                            .unify_branch(prev, checked.ty)
                            .ok_or_else(|| {
                                CompileError::new(
                                    arm_span,
                                    format!(
                                        "match arm type `{}` incompatible with `{}`",
                                        self.checker.types.type_name(checked.ty),
                                        self.checker.types.type_name(prev)
                                    ),
                                )
                            })?,
                    });
                }
            }
            arm_diverged.push(!self.reachable);
            if self.reachable {
                reachable_inits.push(self.init.clone());
            }
            typed_arms.push(TypedMatchArm {
                pattern: typed_pat,
                pattern_owned_locals: pat_owned_locals,
                body,
                result: arm_res,
            });
        }

        let naturally_exhaustive = !has_non_exhaustive_pat
            && match scr.ty {
                Type::Trit => seen_trit.iter().all(|&b| b),
                Type::Bool => seen_bool.iter().all(|&b| b),
                Type::Enum(_) => seen_variants.iter().all(|&b| b),
                _ => false,
            };
        if !saw_wildcard && !naturally_exhaustive {
            return Err(CompileError::new(
                m.span,
                format!(
                    "non-exhaustive `match` on `{}` (cover all values or include `_`)",
                    self.checker.types.type_name(scr.ty)
                ),
            ));
        }

        if !reachable_inits.is_empty() {
            self.init = InitState::join_all(&reachable_inits);
            self.reachable = true;
        } else {
            self.reachable = false;
        }
        if as_expr {
            if m.arms.is_empty() {
                return Err(CompileError::new(
                    m.span,
                    "match expression must contain at least one arm",
                ));
            }
            let final_ty = result_ty.unwrap_or_else(|| hint.unwrap_or(Type::Unit));
            result_ty = Some(final_ty);
            for (arm, diverged) in typed_arms.iter_mut().zip(arm_diverged) {
                if let Some(mut res) = arm.result.take() {
                    if diverged {
                        res.ty = final_ty;
                        arm.result = Some(res);
                    } else {
                        let span = res.span;
                        arm.result = Some(self.coerce_to(res, final_ty, span)?);
                    }
                }
            }
        }
        Ok((scr, consumes_scrutinee, typed_arms, result_ty))
    }
}
