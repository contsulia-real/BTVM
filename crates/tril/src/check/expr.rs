//! Submodule extracted from check.rs.

use super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(super) fn type_check_expr(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
        consume: bool,
        check_borrow: bool,
    ) -> Result<TypedExpr, CompileError> {
        if let Some(value) = self.result_constructor(expr, hint)? {
            return Ok(value);
        }
        match &expr.kind {
            ExprKind::Try(inner) => {
                let err = |msg| CompileError::new(expr.span, msg);
                if self.in_global_init {
                    return Err(err("cannot propagate errors in global initializers"));
                }
                let fn_err = match self.return_type {
                    Type::Enum(eid) => self.checker.types.result_types(eid),
                    _ => None,
                }
                .ok_or_else(|| err("error propagation requires a function returning Result"))?
                .1;
                let value = self.check_expr_consume(inner, None)?;
                let Type::Enum(result_enum) = value.ty else {
                    return Err(err("expected Result operand for '?'"));
                };
                let (ok_ty, err_ty) = self
                    .checker
                    .types
                    .result_types(result_enum)
                    .ok_or_else(|| err("expected Result operand for '?'"))?;
                let convert_err = if fn_err == err_ty {
                    None
                } else {
                    let iface = self.checker.instantiate_iface(
                        GenericIfaceId(0),
                        vec![MonoArg::Type(err_ty)],
                        self.all_scopes,
                        self.mono_depth,
                        expr.span,
                    )?;
                    let methods = self
                        .checker
                        .require_iface_impl(
                            fn_err,
                            iface,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.mono_depth,
                            expr.span,
                        )
                        .map_err(|e| {
                            CompileError::new(
                                expr.span,
                                format!(
                                    "error types must match for '?' or implement From: {}",
                                    e.message
                                ),
                            )
                        })?;
                    Some(methods[0].id)
                };
                Ok(TypedExpr {
                    kind: TypedExprKind::Try {
                        expr: Box::new(value),
                        result_enum,
                        convert_err,
                        ok_ty,
                        err_ty,
                    },
                    ty: ok_ty,
                    span: expr.span,
                })
            }
            ExprKind::GenericInst { .. } => Err(CompileError::new(
                expr.span,
                "generic type requires a supported member",
            )),

            ExprKind::BoolLit(b) => Ok(TypedExpr {
                kind: TypedExprKind::BoolConst(*b),
                ty: Type::Bool,
                span: expr.span,
            }),
            ExprKind::TritLit {
                raw,
                single_trit: true,
            } => {
                let v = match raw.as_str() {
                    "-" => -1,
                    "0" => 0,
                    "+" => 1,
                    _ => unreachable!(),
                };
                Ok(TypedExpr {
                    kind: TypedExprKind::TritConst(v),
                    ty: Type::Trit,
                    span: expr.span,
                })
            }
            ExprKind::TritLit {
                raw,
                single_trit: false,
            } => {
                let val = parse_bt_digits(raw).ok_or_else(|| {
                    CompileError::new(expr.span, "balanced ternary literal out of range")
                })?;
                let ty = match hint {
                    Some(t) if t.is_int() => t,
                    _ => Type::I27,
                };
                let (lo, hi) = ty.int_bounds().unwrap();
                if !(lo..=hi).contains(&val) {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "literal `0t{raw}` out of range for `{}`",
                            self.checker.types.type_name(ty)
                        ),
                    ));
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::IntConst(val as i64),
                    ty,
                    span: expr.span,
                })
            }
            ExprKind::IntLit(raw) => self.parse_int_with_hint(raw, false, hint, expr.span),
            ExprKind::FloatLit(raw) => self.parse_float_with_hint(raw, false, hint, expr.span),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: inner,
            } if matches!(inner.kind, ExprKind::IntLit(_)) => {
                let ExprKind::IntLit(raw) = &inner.kind else {
                    unreachable!();
                };
                self.parse_int_with_hint(raw, true, hint, expr.span)
            }
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: inner,
            } if matches!(inner.kind, ExprKind::FloatLit(_)) => {
                let ExprKind::FloatLit(raw) = &inner.kind else {
                    unreachable!();
                };
                self.parse_float_with_hint(raw, true, hint, expr.span)
            }
            ExprKind::NullLit => {
                let Some(Type::Ptr(pid)) = hint else {
                    return Err(CompileError::new(
                        expr.span,
                        "`null` requires a nullable pointer type context (e.g. `ptr<T>?`)",
                    ));
                };
                let pdef = self.checker.types.ptr_def(pid);
                if !pdef.nullable {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot assign `null` to non-nullable pointer `{}`",
                            self.checker.types.type_name(Type::Ptr(pid))
                        ),
                    ));
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::NullPtr,
                    ty: Type::Ptr(pid),
                    span: expr.span,
                })
            }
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
            ExprKind::StructLit {
                type_path,
                generics,
                fields,
            } => self.check_struct_lit_expr(type_path, generics, fields, hint, expr.span),
            ExprKind::MemberAccess { target, member } => {
                if let ExprKind::GenericInst {
                    target: gen_target,
                    generics: gen_args,
                } = &target.kind
                {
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
                    }
                }
                if let Some(tpath) = extract_ast_path(target) {
                    if !self.has_value(&tpath[0]) {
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
                            if let Some(Type::Enum(heid)) = hint {
                                if self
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
                        if check_borrow {
                            if let Some(path) = self.extract_path_from_typed_expr(&out) {
                                self.check_shared_borrow(&path, expr.span)?;
                            }
                        }
                        return Ok(out);
                    }
                }
                if check_borrow && !recv_is_move {
                    if let Some(path) = self.extract_path_from_typed_expr(&base) {
                        self.check_shared_borrow(&path, target.span)?;
                    }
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
            ExprKind::MemberCall {
                target,
                member,
                generics,
                args,
            } => self.check_member_call_expr(target, member, generics, args, hint, expr.span),
            ExprKind::InfixCall { lhs, method, rhs } => self.check_method_call(
                lhs,
                method,
                std::slice::from_ref(rhs.as_ref()),
                &[],
                hint,
                expr.span,
                true,
            ),
            ExprKind::Unary { op, expr: inner } => match op {
                UnaryOp::Deref => {
                    if !self.in_unsafe {
                        return Err(CompileError::new(
                            expr.span,
                            "pointer dereference `*ptr` requires an `unsafe { ... }` block",
                        ));
                    }
                    let inner_typed = self.check_expr(inner, None)?;
                    let Type::Ptr(pid) = inner_typed.ty else {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot dereference non-pointer type `{}`",
                                self.checker.types.type_name(inner_typed.ty)
                            ),
                        ));
                    };
                    let pdef = self.checker.types.ptr_def(pid).clone();
                    if pdef.nullable {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot dereference nullable pointer `ptr<T>?` directly",
                        ));
                    }
                    if pdef.elem == Type::Unit {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot dereference `ptr<unit>`",
                        ));
                    }
                    if self.checker.types.is_move(pdef.elem) {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot bitwise-copy non-Copy type `{}` through `*ptr`",
                                self.checker.types.type_name(pdef.elem)
                            ),
                        ));
                    }
                    Ok(TypedExpr {
                        kind: TypedExprKind::Deref {
                            ptr: Box::new(inner_typed),
                        },
                        ty: pdef.elem,
                        span: expr.span,
                    })
                }
                UnaryOp::Neg => {
                    let inner_typed = self.check_expr(inner, hint)?;
                    let ok = inner_typed.ty.is_numeric()
                        || matches!(inner_typed.ty, Type::Vec(vid) if self.checker.types.vecs[vid.0].elem.is_numeric());
                    if !ok {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot negate `{}`",
                                self.checker.types.type_name(inner_typed.ty)
                            ),
                        ));
                    }
                    let ty = inner_typed.ty;
                    Ok(TypedExpr {
                        kind: TypedExprKind::Unary {
                            op: UnaryOp::Neg,
                            expr: Box::new(inner_typed),
                        },
                        ty,
                        span: expr.span,
                    })
                }
                UnaryOp::NotBool => {
                    let inner_typed = self.check_expr(inner, hint)?;
                    if inner_typed.ty != Type::Bool {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "`!` / `not` requires `bool` (use `~` for `trit`, found `{}`)",
                                self.checker.types.type_name(inner_typed.ty)
                            ),
                        ));
                    }
                    Ok(TypedExpr {
                        kind: TypedExprKind::Unary {
                            op: UnaryOp::NotBool,
                            expr: Box::new(inner_typed),
                        },
                        ty: Type::Bool,
                        span: expr.span,
                    })
                }
                UnaryOp::NotTrit => {
                    let inner_typed = self.check_expr(inner, hint)?;
                    let ok = inner_typed.ty == Type::Trit
                        || matches!(inner_typed.ty, Type::Vec(vid) if self.checker.types.vecs[vid.0].elem == Type::Trit);
                    if !ok {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "`~` requires `trit` or `vec<trit, N>`, found `{}`",
                                self.checker.types.type_name(inner_typed.ty)
                            ),
                        ));
                    }
                    let ty = inner_typed.ty;
                    Ok(TypedExpr {
                        kind: TypedExprKind::Unary {
                            op: UnaryOp::NotTrit,
                            expr: Box::new(inner_typed),
                        },
                        ty,
                        span: expr.span,
                    })
                }
            },
            ExprKind::Binary { op, lhs, rhs } => self.check_binary(*op, lhs, rhs, expr.span),
            ExprKind::Cast {
                kind,
                expr: inner,
                target,
            } => {
                let tgt = resolve_type(
                    target,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
                )?;
                let inner_typed = self.check_expr(inner, None)?;
                let from_ty = inner_typed.ty;
                if let (CastKind::As, Type::IfaceView(id, is_var)) = (kind, tgt) {
                    return self.check_iface_cast(inner_typed, id, is_var, expr.span);
                }
                if *kind == CastKind::To
                    && tgt == Type::String
                    && (from_ty.is_numeric() || from_ty == Type::Bool)
                {
                    return Ok(TypedExpr {
                        kind: TypedExprKind::StringOp {
                            op: StringOp::Format,
                            args: vec![inner_typed],
                        },
                        ty: tgt,
                        span: expr.span,
                    });
                }
                match kind {
                    CastKind::As => {
                        if from_ty == Type::Bool && tgt == Type::Trit {
                            return Err(CompileError::new(
                                expr.span,
                                "`bool as trit` is forbidden; use `b to trit`",
                            ));
                        }
                        let safe_widen = self.checker.types.can_implicit_widen(from_ty, tgt);
                        if !safe_widen {
                            let is_ptr_cast = matches!(from_ty, Type::Ptr(_))
                                && (tgt == Type::I27 || matches!(tgt, Type::Ptr(_)))
                                || (from_ty == Type::I27 && matches!(tgt, Type::Ptr(_)));
                            if is_ptr_cast {
                                if !self.in_unsafe {
                                    return Err(CompileError::new(
                                        expr.span,
                                        format!(
                                            "pointer cast `{} as {}` requires an `unsafe {{ ... }}` block",
                                            self.checker.types.type_name(from_ty),
                                            self.checker.types.type_name(tgt)
                                        ),
                                    ));
                                }
                            } else {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!(
                                        "`as` requires lossless conversion (`{} as {}` changes value or precision; use `to`)",
                                        self.checker.types.type_name(from_ty),
                                        self.checker.types.type_name(tgt)
                                    ),
                                ));
                            }
                        }
                    }
                    CastKind::To => {
                        if from_ty == Type::Trit && tgt == Type::Bool {
                            return Err(CompileError::new(
                                expr.span,
                                "`trit to bool` is forbidden; use `match` to resolve `0t0` explicitly",
                            ));
                        }
                        let valid = (from_ty == Type::Bool && tgt == Type::Trit)
                            || (from_ty.is_numeric() && tgt.is_numeric());
                        if !valid {
                            return Err(CompileError::new(
                                expr.span,
                                format!(
                                    "invalid conversion `{} to {}`",
                                    self.checker.types.type_name(from_ty),
                                    self.checker.types.type_name(tgt)
                                ),
                            ));
                        }
                    }
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::Cast {
                        kind: *kind,
                        expr: Box::new(inner_typed),
                        from_ty,
                    },
                    ty: tgt,
                    span: expr.span,
                })
            }
            ExprKind::Call {
                callee,
                generics,
                args,
            } => {
                let ExprKind::Ident(name) = &callee.kind else {
                    return Err(CompileError::new(
                        callee.span,
                        "indirect function values are not supported",
                    ));
                };
                self.check_call(name, generics, args, hint, expr.span)
            }
            ExprKind::Spread(_) => Err(CompileError::new(
                expr.span,
                "spread requires a trailing variadic argument position",
            )),
            ExprKind::PrefixCall { callee, arg } => self.check_call(
                callee,
                &[],
                std::slice::from_ref(arg.as_ref()),
                hint,
                expr.span,
            ),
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
            ExprKind::Index { target, index } => {
                let tgt = self.check_expr_base(target, None)?;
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
                    _ => {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot index into non-vector/non-list type `{}`",
                                self.checker.types.type_name(tgt.ty)
                            ),
                        ));
                    }
                };
                if check_borrow {
                    if let Some(path) = self.extract_path_from_typed_expr(&out) {
                        self.check_shared_borrow(&path, expr.span)?;
                    }
                }
                Ok(out)
            }
            ExprKind::StringLit(s) => Ok(TypedExpr {
                kind: TypedExprKind::StringLit(s.as_bytes().to_vec()),
                ty: Type::String,
                span: expr.span,
            }),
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
            ExprKind::IfExpr {
                cond,
                then_block,
                else_block,
            } => {
                let c = self.check_expr(cond, Some(Type::Bool))?;
                if c.ty != Type::Bool {
                    return Err(CompileError::new(
                        cond.span,
                        format!(
                            "`if` condition must be `bool`, found `{}`",
                            self.checker.types.type_name(c.ty)
                        ),
                    ));
                }
                let after_cond_init = self.init.clone();
                let after_cond_reach = self.reachable;
                let (mut tb, then_val) = self.check_value_block_ctx(then_block, hint, consume)?;
                let then_init = self.init.clone();
                let then_reach = self.reachable;

                self.init = after_cond_init;
                self.reachable = after_cond_reach;
                let (mut eb, else_val) = self.check_value_block_ctx(else_block, hint, consume)?;
                let else_init = self.init.clone();
                let else_reach = self.reachable;

                match (then_reach, else_reach) {
                    (true, true) => {
                        self.init = then_init.intersect(&else_init);
                        self.reachable = true;
                    }
                    (true, false) => {
                        self.init = then_init;
                        self.reachable = true;
                    }
                    (false, true) => {
                        self.init = else_init;
                        self.reachable = true;
                    }
                    (false, false) => {
                        self.init = then_init.intersect(&else_init);
                        self.reachable = false;
                    }
                }
                let ty = self
                    .checker
                    .types
                    .unify_branch(then_val.ty, else_val.ty)
                    .ok_or_else(|| {
                        CompileError::new(
                            expr.span,
                            format!(
                                "`if` branch types `{}` and `{}` do not match",
                                self.checker.types.type_name(then_val.ty),
                                self.checker.types.type_name(else_val.ty)
                            ),
                        )
                    })?;
                let tv = self.coerce_to(then_val, ty, tb_span(&mut tb, expr.span))?;
                let ev = self.coerce_to(else_val, ty, tb_span(&mut eb, expr.span))?;
                Ok(TypedExpr {
                    kind: TypedExprKind::IfExpr {
                        cond: Box::new(c),
                        then_block: tb,
                        then_val: Box::new(tv),
                        else_block: eb,
                        else_val: Box::new(ev),
                    },
                    ty,
                    span: expr.span,
                })
            }
            ExprKind::Match(m) => {
                let (scr, consumes_scrutinee, arms, ty_opt) = self.check_match(m, true, hint)?;
                let ty = ty_opt.unwrap();
                Ok(TypedExpr {
                    kind: TypedExprKind::MatchExpr {
                        scrutinee: Box::new(scr),
                        consumes_scrutinee,
                        arms,
                    },
                    ty,
                    span: expr.span,
                })
            }
        }
    }

    pub(super) fn check_value_block_ctx(
        &mut self,
        block: &Block,
        hint: Option<Type>,
        consume: bool,
    ) -> Result<(TypedBlock, TypedExpr), CompileError> {
        let mut stmts = Vec::new();
        self.local_scopes.push(HashMap::new());
        self.func_scopes.push(HashMap::new());
        self.block_owned_stack.push(Vec::new());
        let len = block.stmts.len();
        if len == 0 {
            self.block_owned_stack.pop();
            self.func_scopes.pop();
            self.pop_borrow_scope();
            return Err(CompileError::new(
                block.span,
                "expression block cannot be empty",
            ));
        }
        if self.in_global_init && len > 1 {
            self.block_owned_stack.pop();
            self.func_scopes.pop();
            self.pop_borrow_scope();
            return Err(CompileError::new(
                block.span,
                "statements are not allowed inside global initializer expressions",
            ));
        }
        for s in &block.stmts[..len - 1] {
            let cs = match self.check_stmt(s) {
                Ok(c) => c,
                Err(e) => {
                    self.block_owned_stack.pop();
                    self.func_scopes.pop();
                    self.pop_borrow_scope();
                    return Err(e);
                }
            };
            stmts.extend(cs);
        }
        let val_expr = match &block.stmts[len - 1] {
            Stmt::Expr { expr, .. } => match self.check_expr_ctx(expr, hint, consume) {
                Ok(v) => v,
                Err(e) => {
                    self.block_owned_stack.pop();
                    self.func_scopes.pop();
                    self.pop_borrow_scope();
                    return Err(e);
                }
            },
            other => {
                self.block_owned_stack.pop();
                self.func_scopes.pop();
                self.pop_borrow_scope();
                let _ = other;
                return Err(CompileError::new(
                    block.span,
                    "final item of expression block must be an expression",
                ));
            }
        };
        let owned_locals = self.block_owned_stack.pop().unwrap_or_default();
        self.func_scopes.pop();
        self.pop_borrow_scope();
        self.validate_escape(
            &self.expr_origins(&val_expr),
            self.local_scopes.len(),
            val_expr.span,
        )?;
        Ok((
            TypedBlock {
                owned_locals,
                stmts,
            },
            val_expr,
        ))
    }

    #[inline(never)]
    pub(super) fn check_struct_lit_expr(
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
                if sdef.owner_mod != self.scope.mod_id {
                    if let Some(priv_field) = sdef.fields.iter().find(|f| !f.is_pub) {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "cannot construct struct `{}` directly because field '{}' is private (use a public constructor)",
                                sdef.name, priv_field.name
                            ),
                        ));
                    }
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
            if def_mod.0 != self.scope.mod_id {
                if let Some(priv_field) = st_decl.fields.iter().find(|f| !f.is_pub) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "cannot construct struct `{}` directly because field '{}' is private (use a public constructor)",
                            st_decl.name, priv_field.name
                        ),
                    ));
                }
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
        if sdef.owner_mod != self.scope.mod_id {
            if let Some(priv_field) = sdef.fields.iter().find(|f| !f.is_pub) {
                return Err(CompileError::new(
                    span,
                    format!(
                        "cannot construct struct `{}` directly because field '{}' is private (use a public constructor)",
                        sdef.name, priv_field.name
                    ),
                ));
            }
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

    pub(super) fn check_binary(
        &mut self,
        op: BinaryOp,
        lhs: &Expr,
        rhs: &Expr,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if matches!(op, BinaryOp::BoolAnd | BinaryOp::BoolOr) {
            let lt = self.check_expr(lhs, Some(Type::Bool))?;
            let after_lhs_init = self.init.clone();
            let after_lhs_reach = self.reachable;
            let rt = self.check_expr(rhs, Some(Type::Bool))?;
            if lt.ty != Type::Bool || rt.ty != Type::Bool {
                return Err(CompileError::new(
                    span,
                    format!(
                        "`and` / `&&` / `or` / `||` require `bool` operands, found `{}` and `{}`",
                        self.checker.types.type_name(lt.ty),
                        self.checker.types.type_name(rt.ty)
                    ),
                ));
            }
            if self.reachable {
                self.init = after_lhs_init.intersect(&self.init);
            } else {
                self.init = after_lhs_init;
            }
            self.reachable = after_lhs_reach;
            return Ok(TypedExpr {
                kind: TypedExprKind::Binary {
                    op,
                    lhs: Box::new(lt),
                    rhs: Box::new(rt),
                },
                ty: Type::Bool,
                span,
            });
        }

        // §4.2: Untyped literal / `null` / vector literal checks peer operand's concrete type first!
        let (lt, rt) = if matches!(lhs.kind, ExprKind::NullLit)
            && !matches!(rhs.kind, ExprKind::NullLit)
        {
            let r = self.check_expr(rhs, None)?;
            let null_hint = match r.ty {
                Type::Ptr(pid) => {
                    let pd = self.checker.types.ptrs[pid.0].clone();
                    Some(Type::Ptr(
                        self.checker.types.intern_ptr(pd.elem, pd.is_var, true),
                    ))
                }
                other => Some(other),
            };
            let l = self.check_expr(lhs, null_hint)?;
            (l, r)
        } else if !matches!(lhs.kind, ExprKind::NullLit) && matches!(rhs.kind, ExprKind::NullLit) {
            let l = self.check_expr(lhs, None)?;
            let null_hint = match l.ty {
                Type::Ptr(pid) => {
                    let pd = self.checker.types.ptrs[pid.0].clone();
                    Some(Type::Ptr(
                        self.checker.types.intern_ptr(pd.elem, pd.is_var, true),
                    ))
                }
                other => Some(other),
            };
            let r = self.check_expr(rhs, null_hint)?;
            (l, r)
        } else if Self::needs_type_hint(lhs) && !Self::needs_type_hint(rhs) {
            let r = self.check_expr(rhs, None)?;
            let l = self.check_expr(lhs, Some(r.ty))?;
            (l, r)
        } else if !Self::needs_type_hint(lhs) && Self::needs_type_hint(rhs) {
            let l = self.check_expr(lhs, None)?;
            let r = self.check_expr(rhs, Some(l.ty))?;
            (l, r)
        } else {
            let l = self.check_expr(lhs, None)?;
            let r = self.check_expr(rhs, None)?;
            (l, r)
        };

        if lt.ty == Type::String
            && rt.ty == Type::String
            && matches!(op, BinaryOp::Eq | BinaryOp::Ne)
        {
            let op = if op == BinaryOp::Eq {
                StringOp::Eq
            } else {
                StringOp::Ne
            };
            return Ok(TypedExpr {
                kind: TypedExprKind::StringOp {
                    op,
                    args: vec![lt, rt],
                },
                ty: Type::Bool,
                span,
            });
        }
        match op {
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                if let (Type::Vec(lv), Type::Vec(rv)) = (lt.ty, rt.ty) {
                    if lv != rv {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "incompatible vector operand types `{}` and `{}`",
                                self.checker.types.type_name(lt.ty),
                                self.checker.types.type_name(rt.ty)
                            ),
                        ));
                    }
                    let elem = self.checker.types.vecs[lv.0].elem;
                    if !elem.is_numeric() {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "arithmetic operator requires numeric vector elements, found `{}`",
                                self.checker.types.type_name(lt.ty)
                            ),
                        ));
                    }
                    if op == BinaryOp::Mod && elem.is_float() {
                        return Err(CompileError::new(
                            span,
                            "floating-point `%` / `mod` is not supported in Tril v0.1",
                        ));
                    }
                    return Ok(TypedExpr {
                        kind: TypedExprKind::Binary {
                            op,
                            lhs: Box::new(lt),
                            rhs: Box::new(rt),
                        },
                        ty: Type::Vec(lv),
                        span,
                    });
                }
                let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
                    CompileError::new(
                        span,
                        format!(
                            "incompatible operand types `{}` and `{}`",
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
                        ),
                    )
                })?;
                if op == BinaryOp::Mod && common.is_float() {
                    return Err(CompileError::new(
                        span,
                        "floating-point `%` / `mod` is not supported in Tril v0.1",
                    ));
                }
                let l = self.coerce_to(lt, common, lhs.span)?;
                let r = self.coerce_to(rt, common, rhs.span)?;
                Ok(TypedExpr {
                    kind: TypedExprKind::Binary {
                        op,
                        lhs: Box::new(l),
                        rhs: Box::new(r),
                    },
                    ty: common,
                    span,
                })
            }
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
                    CompileError::new(
                        span,
                        format!(
                            "cannot order `{}` and `{}`",
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
                        ),
                    )
                })?;
                let l = self.coerce_to(lt, common, lhs.span)?;
                let r = self.coerce_to(rt, common, rhs.span)?;
                Ok(TypedExpr {
                    kind: TypedExprKind::Binary {
                        op,
                        lhs: Box::new(l),
                        rhs: Box::new(r),
                    },
                    ty: Type::Bool,
                    span,
                })
            }
            BinaryOp::Eq | BinaryOp::Ne => {
                if lt.ty == Type::Bool && rt.ty == Type::Bool {
                    return Ok(TypedExpr {
                        kind: TypedExprKind::Binary {
                            op,
                            lhs: Box::new(lt),
                            rhs: Box::new(rt),
                        },
                        ty: Type::Bool,
                        span,
                    });
                }
                if let (Type::Ptr(p1), Type::Ptr(p2)) = (lt.ty, rt.ty) {
                    let pd1 = &self.checker.types.ptrs[p1.0];
                    let pd2 = &self.checker.types.ptrs[p2.0];
                    if pd1.elem != pd2.elem {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "cannot compare pointers of different pointee types `{}` and `{}`",
                                self.checker.types.type_name(lt.ty),
                                self.checker.types.type_name(rt.ty)
                            ),
                        ));
                    }
                    return Ok(TypedExpr {
                        kind: TypedExprKind::Binary {
                            op,
                            lhs: Box::new(lt),
                            rhs: Box::new(rt),
                        },
                        ty: Type::Bool,
                        span,
                    });
                }
                if let (Type::Enum(e1), Type::Enum(e2)) = (lt.ty, rt.ty) {
                    if e1 == e2 && self.checker.types.is_unit_only_enum(e1) {
                        return Ok(TypedExpr {
                            kind: TypedExprKind::Binary {
                                op,
                                lhs: Box::new(lt),
                                rhs: Box::new(rt),
                            },
                            ty: Type::Bool,
                            span,
                        });
                    }
                    return Err(CompileError::new(
                        span,
                        format!(
                            "cannot compare `{}` and `{}` with `==`/`is`/`!=`/`is_not` (use `match` for payload enums)",
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
                        ),
                    ));
                }
                if (lt.ty == Type::Bool) != (rt.ty == Type::Bool) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`bool` cannot be compared with `{}` (strict `bool != trit` isolation)",
                            if lt.ty == Type::Bool {
                                self.checker.types.type_name(rt.ty)
                            } else {
                                self.checker.types.type_name(lt.ty)
                            }
                        ),
                    ));
                }
                let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
                    CompileError::new(
                        span,
                        format!(
                            "cannot compare `{}` and `{}`",
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
                        ),
                    )
                })?;
                let l = self.coerce_to(lt, common, lhs.span)?;
                let r = self.coerce_to(rt, common, rhs.span)?;
                Ok(TypedExpr {
                    kind: TypedExprKind::Binary {
                        op,
                        lhs: Box::new(l),
                        rhs: Box::new(r),
                    },
                    ty: Type::Bool,
                    span,
                })
            }
            BinaryOp::TritAnd | BinaryOp::TritXor | BinaryOp::TritOr => {
                if let (Type::Vec(lv), Type::Vec(rv)) = (lt.ty, rt.ty) {
                    if lv == rv && self.checker.types.vecs[lv.0].elem == Type::Trit {
                        return Ok(TypedExpr {
                            kind: TypedExprKind::Binary {
                                op,
                                lhs: Box::new(lt),
                                rhs: Box::new(rt),
                            },
                            ty: Type::Vec(lv),
                            span,
                        });
                    }
                }
                if lt.ty != Type::Trit || rt.ty != Type::Trit {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`&` / `|` / `xor` / `^` require `trit` or matching `vec<trit, N>` operands, found `{}` and `{}`",
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
                        ),
                    ));
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::Binary {
                        op,
                        lhs: Box::new(lt),
                        rhs: Box::new(rt),
                    },
                    ty: Type::Trit,
                    span,
                })
            }
            BinaryOp::BoolAnd | BinaryOp::BoolOr => {
                unreachable!("short-circuit bool operators handled above")
            }
        }
    }

    pub(super) fn coerce_to(
        &self,
        expr: TypedExpr,
        target: Type,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if expr.ty == target {
            self.check_view_copy(&expr)?;
            return Ok(expr);
        }
        if self.checker.types.can_implicit_widen(expr.ty, target) {
            let from_ty = expr.ty;
            return Ok(TypedExpr {
                kind: TypedExprKind::Cast {
                    kind: CastKind::As,
                    expr: Box::new(expr),
                    from_ty,
                },
                ty: target,
                span,
            });
        }
        Err(CompileError::new(
            span,
            format!(
                "expected type `{}`, found `{}`",
                self.checker.types.type_name(target),
                self.checker.types.type_name(expr.ty)
            ),
        ))
    }

    pub(super) fn parse_int_with_hint(
        &self,
        raw: &str,
        negative: bool,
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let ty = match hint {
            Some(t) if t.is_int() => t,
            Some(Type::F27) => {
                let f = parse_decimal_btf(raw, negative, btvm::btf::FloatFormat::Float27)
                    .map_err(|m| CompileError::new(span, m))?;
                return Ok(TypedExpr {
                    kind: TypedExprKind::FloatConst(f),
                    ty: Type::F27,
                    span,
                });
            }
            Some(Type::F54) => {
                let f = parse_decimal_btf(raw, negative, btvm::btf::FloatFormat::Float54)
                    .map_err(|m| CompileError::new(span, m))?;
                return Ok(TypedExpr {
                    kind: TypedExprKind::FloatConst(f),
                    ty: Type::F54,
                    span,
                });
            }
            _ => Type::I27,
        };
        let mag = raw
            .parse::<i128>()
            .map_err(|_| CompileError::new(span, "integer literal exceeds i128"))?;
        let val = if negative { -mag } else { mag };
        let (lo, hi) = ty.int_bounds().unwrap();
        if !(lo..=hi).contains(&val) {
            return Err(CompileError::new(
                span,
                format!(
                    "integer literal {val} out of range for `{}`",
                    self.checker.types.type_name(ty)
                ),
            ));
        }
        if ty == Type::Trit {
            Ok(TypedExpr {
                kind: TypedExprKind::TritConst(val as i8),
                ty: Type::Trit,
                span,
            })
        } else {
            Ok(TypedExpr {
                kind: TypedExprKind::IntConst(val as i64),
                ty,
                span,
            })
        }
    }

    pub(super) fn parse_float_with_hint(
        &self,
        raw: &str,
        negative: bool,
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let ty = match hint {
            Some(Type::F27) => Type::F27,
            _ => Type::F54,
        };
        let format = ty.float_format().unwrap();
        let val =
            parse_decimal_btf(raw, negative, format).map_err(|m| CompileError::new(span, m))?;
        Ok(TypedExpr {
            kind: TypedExprKind::FloatConst(val),
            ty,
            span,
        })
    }
}

pub(super) fn extract_const_vec_index(expr: &TypedExpr, len: u32) -> Option<u32> {
    let val = match expr.kind {
        TypedExprKind::IntConst(v) => v,
        TypedExprKind::TritConst(v) => i64::from(v),
        _ => return None,
    };
    if val >= 0 && val < i64::from(len) {
        Some(val as u32)
    } else {
        None
    }
}

pub(super) fn tb_span(_block: &mut TypedBlock, fallback: Span) -> Span {
    fallback
}

pub(super) fn parse_bt_digits(raw: &str) -> Option<i128> {
    let mut trits: Vec<i8> = Vec::with_capacity(raw.len());
    // `raw` is MSB-first; `decode_balanced_int` expects low-trit-first.
    for b in raw.bytes().rev() {
        let t = match b {
            b'-' => -1,
            b'0' => 0,
            b'+' => 1,
            _ => return None,
        };
        trits.push(t);
    }
    if trits.len() > 27 {
        return None;
    }
    decode_balanced_int(&trits).ok()
}

pub(super) fn unwrap_parens(expr: &Expr) -> &Expr {
    expr
}

pub(super) fn extract_ast_path(expr: &Expr) -> Option<Vec<String>> {
    match &expr.kind {
        ExprKind::Ident(s) => Some(vec![s.clone()]),
        ExprKind::MemberAccess { target, member } => {
            let mut path = extract_ast_path(target)?;
            path.push(member.clone());
            Some(path)
        }
        _ => None,
    }
}

pub(super) fn stmt_span(stmt: &Stmt) -> Span {
    match stmt {
        Stmt::Binding(b) => b.span,
        Stmt::LocalFunc(f) => f.span,
        Stmt::Assign { span, .. }
        | Stmt::If { span, .. }
        | Stmt::For { span, .. }
        | Stmt::While { span, .. }
        | Stmt::Loop { span, .. }
        | Stmt::Unsafe { span, .. }
        | Stmt::Break(span)
        | Stmt::Continue(span)
        | Stmt::Return { span, .. }
        | Stmt::Expr { span, .. } => *span,
        Stmt::Asm(a) => a.span,
        Stmt::Match(m) => m.span,
    }
}
