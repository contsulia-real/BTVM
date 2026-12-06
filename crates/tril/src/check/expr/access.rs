use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(super) fn check_access_expr(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
        consume: bool,
        check_borrow: bool,
    ) -> Result<TypedExpr, CompileError> {
        match &expr.kind {
            ExprKind::Ident(name) => {
                if let Some(entry) = self.lookup_local_only(name).cloned() {
                    if !self.init.must.contains(&entry.id) {
                        return Err(CompileError::new(
                            expr.span,
                            format!("variable '{name}' used before definite initialization"),
                        ));
                    }
                    if !self.init.must_live.contains(&entry.id) {
                        return Err(self.attach_move_note(
                            CompileError::new(expr.span, format!("use of moved variable '{name}'")),
                            entry.id,
                            name,
                        ));
                    }
                    if check_borrow {
                        self.check_shared_borrow(
                            &PlacePath {
                                root: (entry.id, false),
                                steps: Vec::new(),
                            },
                            expr.span,
                        )?;
                    }
                    if consume && self.checker.types.is_move(entry.ty) {
                        if self.in_global_init {
                            return Err(CompileError::new(
                                expr.span,
                                "`move` is not allowed in global initializers",
                            ));
                        }
                        if self.locals[entry.id.0].is_param && !entry.is_move_param {
                            return Err(CompileError::new(
                                expr.span,
                                format!("cannot `move` out of borrowed parameter '{name}'"),
                            ));
                        }
                        self.check_exclusive_borrow(
                            &PlacePath {
                                root: (entry.id, false),
                                steps: Vec::new(),
                            },
                            expr.span,
                            "move",
                        )?;
                        if self.reachable {
                            self.init.mark_moved(entry.id);
                            self.move_spans.insert(entry.id, expr.span);
                        }
                        return Ok(TypedExpr {
                            kind: TypedExprKind::Move { id: entry.id },
                            ty: entry.ty,
                            span: expr.span,
                        });
                    }
                    return Ok(TypedExpr {
                        kind: TypedExprKind::Var {
                            id: entry.id,
                            is_global: false,
                        },
                        ty: entry.ty,
                        span: expr.span,
                    });
                }
                if let Some(&(cval, cty)) = self.subst.consts.get(name) {
                    return Ok(TypedExpr {
                        kind: TypedExprKind::IntConst(i64::from(cval)),
                        ty: cty,
                        span: expr.span,
                    });
                }
                if self.lookup_global(name, expr.span)?.is_none()
                    && let Some(sig) = self.lookup_func(name, expr.span)?
                {
                    return self.make_func_value_thunk(&sig, expr.span);
                }
                let entry = self.lookup_global(name, expr.span)?.ok_or_else(|| {
                    CompileError::new(expr.span, format!("unknown identifier '{name}'"))
                })?;
                if check_borrow {
                    self.check_shared_borrow(
                        &PlacePath {
                            root: (entry.id, true),
                            steps: Vec::new(),
                        },
                        expr.span,
                    )?;
                }
                if consume && self.checker.types.is_move(entry.ty) {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot move out of global variable '{name}' of non-Copy type `{}`",
                            self.checker.types.type_name(entry.ty)
                        ),
                    ));
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::Var {
                        id: entry.id,
                        is_global: true,
                    },
                    ty: entry.ty,
                    span: expr.span,
                })
            }
            ExprKind::Move(inner) => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        expr.span,
                        "`move` is not allowed in global initializers",
                    ));
                }
                if !consume {
                    return Err(CompileError::new(
                        expr.span,
                        "`move` is only allowed in ownership-transferring positions",
                    ));
                }
                let ExprKind::Ident(name) = &unwrap_parens(inner).kind else {
                    return Err(CompileError::new(
                        inner.span,
                        "can only `move` from an owned local variable or `move` parameter",
                    ));
                };
                let Some(entry) = self.lookup_local_only(name).cloned() else {
                    return Err(CompileError::new(
                        inner.span,
                        format!("cannot `move` global or unknown variable '{name}'"),
                    ));
                };
                if self.locals[entry.id.0].is_param && !entry.is_move_param {
                    return Err(CompileError::new(
                        inner.span,
                        format!("cannot `move` out of borrowed parameter '{name}'"),
                    ));
                }
                self.check_exclusive_borrow(
                    &PlacePath {
                        root: (entry.id, false),
                        steps: Vec::new(),
                    },
                    inner.span,
                    "move",
                )?;
                if !self.init.must.contains(&entry.id) {
                    return Err(CompileError::new(
                        inner.span,
                        format!("variable '{name}' used before definite initialization"),
                    ));
                }
                if !self.init.must_live.contains(&entry.id) {
                    return Err(self.attach_move_note(
                        CompileError::new(inner.span, format!("use of moved variable '{name}'")),
                        entry.id,
                        name,
                    ));
                }
                if self.checker.types.is_move(entry.ty) {
                    if self.reachable {
                        self.init.mark_moved(entry.id);
                        self.move_spans.insert(entry.id, expr.span);
                    }
                    Ok(TypedExpr {
                        kind: TypedExprKind::Move { id: entry.id },
                        ty: entry.ty,
                        span: expr.span,
                    })
                } else {
                    Ok(TypedExpr {
                        kind: TypedExprKind::Var {
                            id: entry.id,
                            is_global: false,
                        },
                        ty: entry.ty,
                        span: expr.span,
                    })
                }
            }
            ExprKind::UnsafeBlock(block) => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        expr.span,
                        "`unsafe` blocks are not allowed in global initializers",
                    ));
                }
                let prev_unsafe = self.in_unsafe;
                self.in_unsafe = true;
                let res = (|| -> Result<(TypedBlock, Option<TypedExpr>, Type), CompileError> {
                    self.local_scopes.push(HashMap::new());
                    self.func_scopes.push(HashMap::new());
                    self.block_owned_stack.push(Vec::new());
                    let mut stmts = Vec::new();
                    let len = block.stmts.len();
                    let (val_opt, ty) = if len == 0 {
                        (None, Type::Unit)
                    } else {
                        for s in &block.stmts[..len - 1] {
                            let cs = self.check_stmt(s)?;
                            stmts.extend(cs);
                        }
                        if let Stmt::Expr { expr: last_e, .. } = &block.stmts[len - 1] {
                            let checked = self.check_expr_ctx(last_e, hint, consume)?;
                            if checked.ty == Type::Unit {
                                stmts.push(TypedStmt::Expr(checked));
                                (None, Type::Unit)
                            } else {
                                let t = checked.ty;
                                (Some(checked), t)
                            }
                        } else {
                            let cs = self.check_stmt(&block.stmts[len - 1])?;
                            stmts.extend(cs);
                            (None, Type::Unit)
                        }
                    };
                    let owned_locals = self.block_owned_stack.pop().unwrap_or_default();
                    self.func_scopes.pop();
                    self.pop_borrow_scope();
                    if let Some(value) = &val_opt {
                        self.validate_escape(
                            &self.expr_origins(value),
                            self.local_scopes.len(),
                            value.span,
                        )?;
                    }
                    Ok((
                        TypedBlock {
                            owned_locals,
                            stmts,
                        },
                        val_opt,
                        ty,
                    ))
                })();
                self.in_unsafe = prev_unsafe;
                let (tb, val_opt, ty) = res?;
                Ok(TypedExpr {
                    kind: TypedExprKind::UnsafeBlock {
                        block: tb,
                        val: val_opt.map(Box::new),
                    },
                    ty,
                    span: expr.span,
                })
            }
            ExprKind::MemberAccess { target, member } => {
                if let ExprKind::GenericInst {
                    target: gen_target,
                    generics: gen_args,
                } = &target.kind
                    && let Some(tpath) = extract_ast_path(gen_target)
                    && !self.has_value(&tpath[0])
                {
                    let recv_ty = resolve_type(
                        &TypeRef::named(tpath.clone(), gen_args.clone(), target.span),
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.checker,
                        &self.subst,
                        true,
                        self.mono_depth,
                    )?;
                    if let Type::Enum(eid) = recv_ty {
                        return self.check_enum_variant_ctor(
                            eid,
                            &tpath.join("."),
                            member,
                            &[],
                            &[],
                            expr.span,
                        );
                    }
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "type `{}` has no associated constant '{member}'",
                            self.checker.types.type_name(recv_ty)
                        ),
                    ));
                }
                if let Some(tpath) = extract_ast_path(target)
                    && !self.has_value(&tpath[0])
                {
                    if let Ok(Type::Enum(eid)) = resolve_type_path(
                        &tpath,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        false,
                        expr.span,
                    ) {
                        return self.check_enum_variant_ctor(
                            eid,
                            &tpath.join("."),
                            member,
                            &[],
                            &[],
                            expr.span,
                        );
                    }
                    if let Ok(GenericTypeTemplate::Enum(geid)) = resolve_generic_type_path(
                        &tpath,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        target.span,
                    ) {
                        if let Some(Type::Enum(heid)) = hint
                            && self
                                .checker
                                .types
                                .enum_origin(heid)
                                .is_some_and(|(id, _)| id == geid.0)
                        {
                            return self.check_enum_variant_ctor(
                                heid,
                                &tpath.join("."),
                                member,
                                &[],
                                &[],
                                expr.span,
                            );
                        }
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot infer generic arguments for enum `{}.{member}`; specify `<...>` or provide type context",
                                tpath.join(".")
                            ),
                        ));
                    }
                    if let Ok(mid) =
                        resolve_module_path(self.scope, self.all_scopes, &tpath, expr.span)
                    {
                        let tscope = &self.all_scopes[mid.0];
                        if let Some(gb) = tscope.export_globals.get(member) {
                            let entry = gb.resolve(expr.span)?;
                            if check_borrow {
                                self.check_shared_borrow(
                                    &PlacePath {
                                        root: (entry.id, true),
                                        steps: Vec::new(),
                                    },
                                    expr.span,
                                )?;
                            }
                            if consume && self.checker.types.is_move(entry.ty) {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!(
                                        "cannot move out of global `{}.{member}`",
                                        tpath.join(".")
                                    ),
                                ));
                            }
                            return Ok(TypedExpr {
                                kind: TypedExprKind::Var {
                                    id: entry.id,
                                    is_global: true,
                                },
                                ty: entry.ty,
                                span: expr.span,
                            });
                        }
                        if let Some(fb) = tscope.export_funcs.get(member) {
                            let sig = fb.resolve(expr.span)?;
                            return self.make_func_value_thunk(&sig, expr.span);
                        }
                        let msg = if tscope.own_globals.contains_key(member) {
                            format!(
                                "global '{member}' in module '{}' is private (requires `pub`)",
                                tpath.join(".")
                            )
                        } else {
                            format!(
                                "module '{}' has no exported value '{member}'",
                                tpath.join(".")
                            )
                        };
                        return Err(CompileError::new(expr.span, msg));
                    }
                }
                let recv_is_move = matches!(unwrap_parens(target).kind, ExprKind::Move(_));
                let base = if recv_is_move {
                    self.check_expr_consume(target, None)?
                } else {
                    self.check_expr_base(target, None)?
                };
                if let Type::Struct(sid) = base.ty {
                    let sdef = &self.checker.types.structs[sid.0];
                    if let Some((fidx, fdef)) = sdef
                        .fields
                        .iter()
                        .enumerate()
                        .find(|(_, f)| &f.name == member)
                    {
                        if sdef.owner_mod != self.scope.mod_id && !fdef.is_pub {
                            return Err(CompileError::new(
                                expr.span,
                                format!("field '{member}' of struct `{}` is private", sdef.name),
                            ));
                        }
                        if consume && self.checker.types.is_move(fdef.ty) {
                            return Err(CompileError::new(
                                expr.span,
                                format!(
                                    "cannot move non-Copy field '{member}' out of struct `{}`",
                                    sdef.name
                                ),
                            ));
                        }
                        let out = TypedExpr {
                            kind: TypedExprKind::FieldAccess {
                                field_idx: fidx,
                                offset_trits: fdef.offset_trits,
                                base: Box::new(base),
                            },
                            ty: fdef.ty,
                            span: expr.span,
                        };
                        if check_borrow && let Some(path) = self.extract_path_from_typed_expr(&out)
                        {
                            self.check_shared_borrow(&path, expr.span)?;
                        }
                        return Ok(out);
                    }
                }
                if check_borrow
                    && !recv_is_move
                    && let Some(path) = self.extract_path_from_typed_expr(&base)
                {
                    self.check_shared_borrow(&path, target.span)?;
                }
                self.check_method_call_on_receiver(
                    target,
                    base,
                    recv_is_move,
                    member,
                    &[],
                    &[],
                    hint,
                    expr.span,
                    false,
                )
            }
            ExprKind::Index { target, index } => {
                let tgt = self.check_expr_base(target, None)?;
                if matches!(tgt.ty, Type::Vec(_) | Type::Slice(_) | Type::List(_)) {
                    let guard_path =
                        if matches!(tgt.ty, Type::List(_)) || self.checker.types.is_move(tgt.ty) {
                            self.extract_path_from_typed_expr(&tgt)
                        } else {
                            None
                        };
                    let idx = self.with_borrow_guard(
                        guard_path,
                        false,
                        "index target",
                        index.span,
                        |this| this.check_expr(index, Some(Type::I27)),
                    )?;
                    if !idx.ty.is_int() {
                        return Err(CompileError::new(
                            index.span,
                            format!(
                                "index must be a balanced integer, found `{}`",
                                self.checker.types.type_name(idx.ty)
                            ),
                        ));
                    }
                    let idx_i27 = self.coerce_to(idx, Type::I27, index.span)?;
                    let out = match tgt.ty {
                        Type::Vec(vid) => {
                            let vdef = self.checker.types.vecs[vid.0].clone();
                            if consume && self.checker.types.is_move(vdef.elem) {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!(
                                        "cannot move non-Copy element `{}` out of fixed vector",
                                        self.checker.types.type_name(vdef.elem)
                                    ),
                                ));
                            }
                            let const_index = extract_const_vec_index(&idx_i27, vdef.len);
                            TypedExpr {
                                kind: TypedExprKind::Index {
                                    target: Box::new(tgt),
                                    index: Box::new(idx_i27),
                                    len: vdef.len,
                                    elem_width_trits: vdef.elem_width_trits,
                                    const_index,
                                },
                                ty: vdef.elem,
                                span: expr.span,
                            }
                        }
                        Type::Slice(id) => {
                            let def = self.checker.types.slice_def(id);
                            if consume && self.checker.types.is_move(def.elem) {
                                return Err(CompileError::new(
                                    expr.span,
                                    "cannot move an element out of a borrowed variadic slice",
                                ));
                            }
                            TypedExpr {
                                kind: TypedExprKind::SliceIndex {
                                    slice: Box::new(tgt),
                                    index: Box::new(idx_i27),
                                    elem_width_trits: def.elem_width_trits,
                                },
                                ty: def.readonly_elem(),
                                span: expr.span,
                            }
                        }
                        Type::List(lid) => {
                            let ldef = self.checker.types.lists[lid.0].clone();
                            if consume && self.checker.types.is_move(ldef.elem) {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!(
                                        "cannot move non-Copy element `{}` out of `list`",
                                        self.checker.types.type_name(ldef.elem)
                                    ),
                                ));
                            }
                            TypedExpr {
                                kind: TypedExprKind::ListIndex {
                                    target: Box::new(tgt),
                                    index: Box::new(idx_i27),
                                    elem_width_trits: ldef.elem_width_trits,
                                },
                                ty: ldef.elem,
                                span: expr.span,
                            }
                        }
                        _ => unreachable!(),
                    };
                    if check_borrow && let Some(path) = self.extract_path_from_typed_expr(&out) {
                        self.check_shared_borrow(&path, expr.span)?;
                    }
                    return Ok(out);
                }

                if check_borrow
                    && !matches!(unwrap_parens(target).kind, ExprKind::Move(_))
                    && let Some(path) = self.extract_path_from_typed_expr(&tgt)
                {
                    self.check_shared_borrow(&path, target.span)?;
                }
                self.checker
                    .ensure_impls(tgt.ty, self.all_scopes, self.mono_depth, expr.span)?;
                let mid = ModuleId(self.scope.mod_id);
                let mut candidates: Vec<(FuncSig, Type)> = Vec::new();
                for ((target_ty, iface_id), (owner, public, sigs)) in &self.checker.impls.resolved {
                    if *target_ty == tgt.ty
                        && (*public || *owner == mid)
                        && let Some((origin_id, mono_args)) =
                            self.checker.types.iface_origin(*iface_id)
                        && origin_id == INDEX_GENERIC.0
                        && let Some(MonoArg::Type(key_ty)) = mono_args.first()
                    {
                        candidates.push((sigs[0].clone(), *key_ty));
                    }
                }
                if candidates.is_empty() {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot index into non-vector/non-list type `{}`",
                            self.checker.types.type_name(tgt.ty)
                        ),
                    ));
                }
                if self.in_global_init {
                    return Err(CompileError::new(
                        expr.span,
                        "function calls are not allowed in global initializers",
                    ));
                }
                if candidates.len() == 1 {
                    let (sig, _) = candidates.into_iter().next().unwrap();
                    return self.check_call_with_args(
                        &sig,
                        "index",
                        &[target, index],
                        Some(tgt),
                        expr.span,
                    );
                }
                let guard_path = self.extract_path_from_typed_expr(&tgt);
                let idx_checked = self.with_borrow_guard(
                    guard_path,
                    false,
                    "index target",
                    index.span,
                    |this| this.check_expr(index, None),
                )?;
                let picked = candidates
                    .iter()
                    .find(|(_, kty)| *kty == idx_checked.ty)
                    .or_else(|| {
                        candidates.iter().find(|(_, kty)| {
                            self.checker.types.can_implicit_widen(idx_checked.ty, *kty)
                        })
                    })
                    .cloned()
                    .ok_or_else(|| {
                        CompileError::new(
                            index.span,
                            format!(
                                "no `Index` implementation on `{}` matches key type `{}`",
                                self.checker.types.type_name(tgt.ty),
                                self.checker.types.type_name(idx_checked.ty)
                            ),
                        )
                    })?;
                let idx_coerced = self.coerce_to(idx_checked, picked.1, index.span)?;
                self.hold_expr_borrows(&tgt);
                self.hold_expr_borrows(&idx_coerced);
                Ok(TypedExpr {
                    kind: TypedExprKind::Call {
                        func: picked.0.id,
                        args: vec![tgt, idx_coerced],
                    },
                    ty: picked.0.return_type,
                    span: expr.span,
                })
            }
            _ => unreachable!("non-access expr passed to check_access_expr"),
        }
    }
}
