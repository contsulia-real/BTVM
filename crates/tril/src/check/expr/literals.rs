use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(super) fn check_literal_compound_expr(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
    ) -> Result<TypedExpr, CompileError> {
        match &expr.kind {
            ExprKind::VecLit(elems) => {
                if elems.is_empty() {
                    let Some(Type::Vec(hvid)) = hint else {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot infer element type for empty vector literal `[]`",
                        ));
                    };
                    let hlen = self.checker.types.vecs[hvid.0].len;
                    if hlen != 0 {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "expected `{}`, found empty vector literal `[]`",
                                self.checker.types.type_name(Type::Vec(hvid))
                            ),
                        ));
                    }
                    return Ok(TypedExpr {
                        kind: TypedExprKind::VecLit {
                            vec_id: hvid,
                            elems: Vec::new(),
                        },
                        ty: Type::Vec(hvid),
                        span: expr.span,
                    });
                }
                let elem_hint = match hint {
                    Some(Type::Vec(hvid)) => Some(self.checker.types.vecs[hvid.0].elem),
                    _ => None,
                };
                let mut checked = Vec::with_capacity(elems.len());
                for e in elems {
                    let ce = self.check_expr_consume(e, elem_hint)?;
                    if ce.ty == Type::Unit {
                        return Err(CompileError::new(
                            e.span,
                            "vector literal elements cannot have type `unit`",
                        ));
                    }
                    self.hold_expr_borrows(&ce);
                    checked.push(ce);
                }
                let target_elem =
                    if let Some(eh) = elem_hint {
                        eh
                    } else {
                        let mut common = checked[0].ty;
                        for ce in &checked[1..] {
                            common = self.checker.types.unify_branch(common, ce.ty).ok_or_else(
                                || {
                                    CompileError::new(
                                        ce.span,
                                        format!(
                                            "vector element type `{}` incompatible with `{}`",
                                            self.checker.types.type_name(ce.ty),
                                            self.checker.types.type_name(common)
                                        ),
                                    )
                                },
                            )?;
                        }
                        common
                    };
                let mut coerced = Vec::with_capacity(checked.len());
                for (ce, ast_e) in checked.into_iter().zip(elems) {
                    coerced.push(self.coerce_to(ce, target_elem, ast_e.span)?);
                }
                let len = u32::try_from(coerced.len()).map_err(|_| {
                    CompileError::new(expr.span, "vector literal length exceeds u32")
                })?;
                let vid = self
                    .checker
                    .types
                    .intern_vec_checked(target_elem, len)
                    .map_err(|m| CompileError::new(expr.span, m))?;
                Ok(TypedExpr {
                    kind: TypedExprKind::VecLit {
                        vec_id: vid,
                        elems: coerced,
                    },
                    ty: Type::Vec(vid),
                    span: expr.span,
                })
            }
            ExprKind::VecRepeat {
                value,
                len,
                len_span,
            } => {
                let resolved_len = match len {
                    ConstLenExpr::Literal(n) => *n,
                    ConstLenExpr::Param(name) => self
                        .subst
                        .consts
                        .get(name)
                        .map(|&(v, _)| v)
                        .ok_or_else(|| {
                            CompileError::new(
                                *len_span,
                                format!("unknown const generic length parameter '{name}'"),
                            )
                        })?,
                };
                let elem_hint = match hint {
                    Some(Type::Vec(hvid)) => Some(self.checker.types.vecs[hvid.0].elem),
                    _ => None,
                };
                let val_checked = self.check_expr_ctx(value, elem_hint, resolved_len == 1)?;
                if val_checked.ty == Type::Unit {
                    return Err(CompileError::new(
                        value.span,
                        "vector element cannot have type `unit`",
                    ));
                }
                let val_final = if let Some(eh) = elem_hint {
                    self.coerce_to(val_checked, eh, value.span)?
                } else {
                    val_checked
                };
                if resolved_len > 1 && self.checker.types.is_move(val_final.ty) {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot repeat non-Copy type `{}` in `[val; {resolved_len}]`",
                            self.checker.types.type_name(val_final.ty)
                        ),
                    ));
                }
                if resolved_len > 1
                    && self.checker.types.contains_var_iface_view(val_final.ty)
                    && !Self::is_slice_element(&val_final)
                    && !self
                        .expr_origins(&val_final)
                        .iter()
                        .any(|o| o.from_readonly_slice)
                {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot repeat type `{}` containing a mutable interface view in `[val; {resolved_len}]`",
                            self.checker.types.type_name(val_final.ty)
                        ),
                    ));
                }
                let vid = self
                    .checker
                    .types
                    .intern_vec_checked(val_final.ty, resolved_len)
                    .map_err(|m| CompileError::new(*len_span, m))?;
                Ok(TypedExpr {
                    kind: TypedExprKind::VecRepeat {
                        vec_id: vid,
                        value: Box::new(val_final),
                        len: resolved_len,
                    },
                    ty: Type::Vec(vid),
                    span: expr.span,
                })
            }
            ExprKind::StringInterp(parts) => {
                let saved_borrows = self.active_borrows.len();
                let res = (|| -> Result<TypedExpr, CompileError> {
                    let mut pieces: Vec<TypedExpr> = Vec::with_capacity(parts.len());
                    for part in parts {
                        let piece = match part {
                            StringInterpPart::Literal(s, sp) => TypedExpr {
                                kind: TypedExprKind::StringLit(s.as_bytes().to_vec()),
                                ty: Type::String,
                                span: *sp,
                            },
                            StringInterpPart::Expr(e) => {
                                let checked = self.check_expr(e, None)?;
                                let formatted = match checked.ty {
                                    Type::String => checked,
                                    Type::IfaceView(iface_id, _) if iface_id == DISPLAY => {
                                        TypedExpr {
                                            kind: TypedExprKind::IfaceCall {
                                                receiver: Box::new(checked),
                                                iface_id: DISPLAY,
                                                method_idx: 0,
                                                args: Vec::new(),
                                            },
                                            ty: Type::String,
                                            span: e.span,
                                        }
                                    }
                                    other => {
                                        let methods = self.checker.require_iface_impl(
                                            other,
                                            DISPLAY,
                                            ModuleId(self.scope.mod_id),
                                            self.all_scopes,
                                            self.mono_depth,
                                            e.span,
                                        )?;
                                        TypedExpr {
                                            kind: TypedExprKind::Call {
                                                func: methods[0].id,
                                                args: vec![checked],
                                            },
                                            ty: Type::String,
                                            span: e.span,
                                        }
                                    }
                                };
                                self.hold_expr_borrows(&formatted);
                                formatted
                            }
                        };
                        pieces.push(piece);
                    }
                    if pieces.is_empty() {
                        return Ok(TypedExpr {
                            kind: TypedExprKind::StringLit(Vec::new()),
                            ty: Type::String,
                            span: expr.span,
                        });
                    }
                    let mut iter = pieces.into_iter();
                    let first = iter.next().unwrap();
                    let mut acc = if iter.len() == 0
                        && !matches!(
                            first.kind,
                            TypedExprKind::StringLit(_)
                                | TypedExprKind::StringOp { .. }
                                | TypedExprKind::Call { .. }
                                | TypedExprKind::IfaceCall { .. }
                        ) {
                        TypedExpr {
                            kind: TypedExprKind::StringOp {
                                op: StringOp::Clone,
                                args: vec![first],
                            },
                            ty: Type::String,
                            span: expr.span,
                        }
                    } else {
                        first
                    };
                    for piece in iter {
                        let span = acc.span.merge(piece.span);
                        acc = TypedExpr {
                            kind: TypedExprKind::StringOp {
                                op: StringOp::Concat,
                                args: vec![acc, piece],
                            },
                            ty: Type::String,
                            span,
                        };
                    }
                    Ok(acc)
                })();
                self.active_borrows.truncate(saved_borrows);
                res
            }
            _ => unreachable!("non-literal compound expr"),
        }
    }

    #[inline(never)]
    pub(in crate::check) fn check_struct_lit_expr(
        &mut self,
        type_path: &[String],
        generics: &[TypeArg],
        fields: &[(String, Expr, Span)],
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if generics.is_empty() {
            if let Ok(st_ty) = resolve_type_path(
                type_path,
                ModuleId(self.scope.mod_id),
                self.all_scopes,
                false,
                span,
            ) {
                let Type::Struct(sid) = st_ty else {
                    return Err(CompileError::new(
                        span,
                        format!("`{}` is not a struct type", type_path.join(".")),
                    ));
                };
                let sdef = self.checker.types.structs[sid.0].clone();
                if sdef.owner_mod != self.scope.mod_id
                    && let Some(priv_field) = sdef.fields.iter().find(|f| !f.is_pub)
                {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "cannot construct struct `{}` directly because field '{}' is private (use a public constructor)",
                            sdef.name, priv_field.name
                        ),
                    ));
                }
                let mut provided = HashMap::with_capacity(fields.len());
                let mut typed_fields = Vec::with_capacity(fields.len());
                for (fname, fexpr, fspan) in fields {
                    if provided.contains_key(fname.as_str()) {
                        return Err(CompileError::new(
                            *fspan,
                            format!(
                                "duplicate field '{fname}' in '{}' literal",
                                type_path.join(".")
                            ),
                        ));
                    }
                    let Some(fdef) = sdef.fields.iter().find(|f| &f.name == fname) else {
                        return Err(CompileError::new(
                            *fspan,
                            format!("struct '{}' has no field '{fname}'", type_path.join(".")),
                        ));
                    };
                    let checked = self.check_expr_consume(fexpr, Some(fdef.ty))?;
                    let coerced = self.coerce_to(checked, fdef.ty, fexpr.span)?;
                    provided.insert(fname.as_str(), fdef.offset_trits);
                    self.hold_expr_borrows(&coerced);
                    typed_fields.push((fdef.offset_trits, coerced));
                }
                for fdef in &sdef.fields {
                    if !provided.contains_key(fdef.name.as_str()) {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "missing field '{}' in '{}' literal",
                                fdef.name,
                                type_path.join(".")
                            ),
                        ));
                    }
                }
                return Ok(TypedExpr {
                    kind: TypedExprKind::StructLit {
                        struct_id: sid,
                        fields: typed_fields,
                    },
                    ty: Type::Struct(sid),
                    span,
                });
            }

            let tpl = resolve_generic_type_path(
                type_path,
                ModuleId(self.scope.mod_id),
                self.all_scopes,
                span,
            )?;
            let GenericTypeTemplate::Struct(gsid) = tpl else {
                return Err(CompileError::new(
                    span,
                    format!("`{}` is not a struct type", type_path.join(".")),
                ));
            };
            let (def_mod, st_decl) = self.checker.generic_structs[gsid.0];
            if def_mod.0 != self.scope.mod_id
                && let Some(priv_field) = st_decl.fields.iter().find(|f| !f.is_pub)
            {
                return Err(CompileError::new(
                    span,
                    format!(
                        "cannot construct struct `{}` directly because field '{}' is private (use a public constructor)",
                        st_decl.name, priv_field.name
                    ),
                ));
            }

            let trial_subst = match hint {
                Some(Type::Struct(hsid)) => match self.checker.types.struct_origin(hsid) {
                    Some((orig_id, orig_args)) if orig_id == gsid.0 => {
                        let cloned = orig_args.to_vec();
                        build_subst_from_mono(
                            &st_decl.generics,
                            &cloned,
                            def_mod,
                            self.all_scopes,
                            self.checker,
                        )?
                    }
                    _ => SubstEnv::empty(),
                },
                _ => SubstEnv::empty(),
            };

            let mut seen_names: HashSet<&str> = HashSet::with_capacity(fields.len());
            let mut infer_subst = SubstEnv::empty();
            let mut expandable: HashSet<String> = HashSet::new();
            let mut raw_checked: Vec<(&str, TypedExpr, Span)> = Vec::with_capacity(fields.len());
            for (fname, fexpr, fspan) in fields {
                if !seen_names.insert(fname.as_str()) {
                    return Err(CompileError::new(
                        *fspan,
                        format!(
                            "duplicate field '{fname}' in '{}' literal",
                            type_path.join(".")
                        ),
                    ));
                }
                let Some(fdecl) = st_decl.fields.iter().find(|f| &f.name == fname) else {
                    return Err(CompileError::new(
                        *fspan,
                        format!("struct '{}' has no field '{fname}'", type_path.join(".")),
                    ));
                };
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
                let checked = self.check_expr_consume(fexpr, f_hint)?;
                unify_type_ref(
                    &fdecl.ty,
                    checked.ty,
                    def_mod,
                    self.all_scopes,
                    &st_decl.generics,
                    &mut infer_subst,
                    &mut expandable,
                    self.checker,
                    true,
                    *fspan,
                )?;
                self.hold_expr_borrows(&checked);
                raw_checked.push((fname.as_str(), checked, fexpr.span));
            }
            for fdecl in &st_decl.fields {
                if !seen_names.contains(fdecl.name.as_str()) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "missing field '{}' in '{}' literal",
                            fdecl.name,
                            type_path.join(".")
                        ),
                    ));
                }
            }
            for (k, v) in trial_subst.types {
                infer_subst.types.entry(k).or_insert(v);
            }
            for (k, v) in trial_subst.consts {
                infer_subst.consts.entry(k).or_insert(v);
            }
            let mut mono_args = Vec::with_capacity(st_decl.generics.len());
            for gp in &st_decl.generics {
                match gp {
                    GenericParam::Type { name, .. } => {
                        let Some(&ty) = infer_subst.types.get(name) else {
                            return Err(CompileError::new(
                                span,
                                format!(
                                    "cannot infer generic type parameter `{name}` for struct '{}'; specify `<...>` explicitly",
                                    type_path.join(".")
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
                                    "cannot infer const generic parameter `{name}` for struct '{}'; specify `<...>` explicitly",
                                    type_path.join(".")
                                ),
                            ));
                        };
                        mono_args.push(MonoArg::Const(val));
                    }
                }
            }
            let sid = self.checker.instantiate_struct(
                gsid,
                mono_args,
                self.all_scopes,
                self.mono_depth,
                true,
                span,
            )?;
            let sdef = self.checker.types.structs[sid.0].clone();
            let mut typed_fields = Vec::with_capacity(raw_checked.len());
            for (fname, checked, fspan) in raw_checked {
                let fdef = sdef
                    .fields
                    .iter()
                    .find(|f| f.name == fname)
                    .expect("checked field");
                let coerced = self.coerce_to(checked, fdef.ty, fspan)?;
                self.hold_expr_borrows(&coerced);
                typed_fields.push((fdef.offset_trits, coerced));
            }
            return Ok(TypedExpr {
                kind: TypedExprKind::StructLit {
                    struct_id: sid,
                    fields: typed_fields,
                },
                ty: Type::Struct(sid),
                span,
            });
        }

        let st_ty = resolve_type(
            &TypeRef {
                is_var: false,
                nullable: false,
                path: type_path.to_vec(),
                generics: generics.to_vec(),
                span,
            },
            ModuleId(self.scope.mod_id),
            self.all_scopes,
            self.checker,
            &self.subst,
            true,
            self.mono_depth,
        )?;
        let Type::Struct(sid) = st_ty else {
            return Err(CompileError::new(
                span,
                format!("`{}` is not a struct type", type_path.join(".")),
            ));
        };
        let sdef = self.checker.types.structs[sid.0].clone();
        if sdef.owner_mod != self.scope.mod_id
            && let Some(priv_field) = sdef.fields.iter().find(|f| !f.is_pub)
        {
            return Err(CompileError::new(
                span,
                format!(
                    "cannot construct struct `{}` directly because field '{}' is private (use a public constructor)",
                    sdef.name, priv_field.name
                ),
            ));
        }
        let mut provided = HashMap::with_capacity(fields.len());
        let mut typed_fields = Vec::with_capacity(fields.len());
        for (fname, fexpr, fspan) in fields {
            if provided.contains_key(fname.as_str()) {
                return Err(CompileError::new(
                    *fspan,
                    format!(
                        "duplicate field '{fname}' in '{}' literal",
                        type_path.join(".")
                    ),
                ));
            }
            let Some(fdef) = sdef.fields.iter().find(|f| &f.name == fname) else {
                return Err(CompileError::new(
                    *fspan,
                    format!("struct '{}' has no field '{fname}'", type_path.join(".")),
                ));
            };
            let checked = self.check_expr_consume(fexpr, Some(fdef.ty))?;
            let coerced = self.coerce_to(checked, fdef.ty, fexpr.span)?;
            provided.insert(fname.as_str(), fdef.offset_trits);
            self.hold_expr_borrows(&coerced);
            typed_fields.push((fdef.offset_trits, coerced));
        }
        for fdef in &sdef.fields {
            if !provided.contains_key(fdef.name.as_str()) {
                return Err(CompileError::new(
                    span,
                    format!(
                        "missing field '{}' in '{}' literal",
                        fdef.name,
                        type_path.join(".")
                    ),
                ));
            }
        }
        Ok(TypedExpr {
            kind: TypedExprKind::StructLit {
                struct_id: sid,
                fields: typed_fields,
            },
            ty: Type::Struct(sid),
            span,
        })
    }
}
