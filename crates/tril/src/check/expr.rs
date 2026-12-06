//! Submodule extracted from check.rs.

use super::*;

mod access;
mod literals;
mod ops;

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
            ExprKind::Ident(_)
            | ExprKind::Move(_)
            | ExprKind::UnsafeBlock(_)
            | ExprKind::MemberAccess { .. }
            | ExprKind::Index { .. } => self.check_access_expr(expr, hint, consume, check_borrow),
            ExprKind::StructLit {
                type_path,
                generics,
                fields,
            } => self.check_struct_lit_expr(type_path, generics, fields, hint, expr.span),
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
            ExprKind::Unary { .. } | ExprKind::Cast { .. } => {
                self.check_unary_or_cast_expr(expr, hint, consume)
            }
            ExprKind::Binary { op, lhs, rhs } => self.check_binary(*op, lhs, rhs, expr.span),
            ExprKind::Call {
                callee,
                generics,
                args,
            } => {
                if let ExprKind::Ident(name) = &callee.kind {
                    let is_func_val_var = self
                        .lookup_local_only(name)
                        .is_some_and(|e| matches!(e.ty, Type::Func(..)))
                        || (self.lookup_local_only(name).is_none()
                            && self
                                .lookup_global(name, callee.span)
                                .ok()
                                .flatten()
                                .is_some_and(|e| matches!(e.ty, Type::Func(..))));
                    if is_func_val_var {
                        if !generics.is_empty() {
                            return Err(CompileError::new(
                                callee.span,
                                "function values cannot take explicit generic arguments",
                            ));
                        }
                        let callee_typed = self.check_expr(callee, None)?;
                        let Type::Func(ftid, is_var) = callee_typed.ty else {
                            unreachable!();
                        };
                        return self.check_closure_call_on_typed(
                            callee_typed,
                            ftid,
                            is_var,
                            args,
                            expr.span,
                        );
                    }
                    return self.check_call(name, generics, args, hint, expr.span);
                }
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        callee.span,
                        "indirect function calls cannot take explicit generic arguments",
                    ));
                }
                let callee_typed = self.check_expr(callee, None)?;
                let Type::Func(ftid, is_var) = callee_typed.ty else {
                    return Err(CompileError::new(
                        callee.span,
                        format!(
                            "expected callable function value, found `{}`",
                            self.checker.types.type_name(callee_typed.ty)
                        ),
                    ));
                };
                self.check_closure_call_on_typed(callee_typed, ftid, is_var, args, expr.span)
            }
            ExprKind::Closure {
                params,
                return_type,
                body,
            } => self.check_closure_expr(params, return_type.as_ref(), body, hint, expr.span),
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
            ExprKind::VecLit(_) | ExprKind::VecRepeat { .. } | ExprKind::StringInterp(_) => {
                self.check_literal_compound_expr(expr, hint)
            }
            ExprKind::TupleLit(elems) => {
                if elems.is_empty() {
                    return Ok(TypedExpr {
                        kind: TypedExprKind::UnsafeBlock {
                            block: TypedBlock {
                                owned_locals: Vec::new(),
                                stmts: Vec::new(),
                            },
                            val: None,
                        },
                        ty: Type::Unit,
                        span: expr.span,
                    });
                }
                let hint_elems = hint.and_then(|h| self.checker.types.tuple_elems(h));
                let mut typed_elems = Vec::with_capacity(elems.len());
                let mut elem_tys = Vec::with_capacity(elems.len());
                for (i, el) in elems.iter().enumerate() {
                    let ehint = hint_elems
                        .as_ref()
                        .filter(|he| he.len() == elems.len())
                        .map(|he| he[i]);
                    let te = self.check_expr_consume(el, ehint)?;
                    let te = if let Some(expected) = ehint {
                        self.coerce_to(te, expected, el.span)?
                    } else {
                        te
                    };
                    if te.ty == Type::Unit {
                        return Err(CompileError::new(
                            el.span,
                            "tuple element cannot have `unit` type",
                        ));
                    }
                    elem_tys.push(te.ty);
                    typed_elems.push(te);
                }
                let tup_ty = self.checker.types.intern_tuple(elem_tys);
                let Type::Struct(sid) = tup_ty else {
                    unreachable!("non-empty tuple is always a struct");
                };
                let fields: Vec<(u32, TypedExpr)> = self.checker.types.structs[sid.0]
                    .fields
                    .iter()
                    .map(|f| f.offset_trits)
                    .zip(typed_elems)
                    .collect();
                Ok(TypedExpr {
                    kind: TypedExprKind::StructLit {
                        struct_id: sid,
                        fields,
                    },
                    ty: tup_ty,
                    span: expr.span,
                })
            }
            ExprKind::Range {
                start,
                end,
                inclusive,
            } => {
                let s0 = self.check_expr(start, Some(Type::I27))?;
                let s = self.coerce_to(s0, Type::I27, start.span)?;
                let e0 = self.check_expr(end, Some(Type::I27))?;
                let e = self.coerce_to(e0, Type::I27, end.span)?;
                let sid = if *inclusive {
                    self.checker.types.range_incl_struct
                } else {
                    self.checker.types.range_struct
                };
                Ok(TypedExpr {
                    kind: TypedExprKind::StructLit {
                        struct_id: sid,
                        fields: vec![(0, s), (27, e)],
                    },
                    ty: Type::Struct(sid),
                    span: expr.span,
                })
            }
            ExprKind::StringLit(s) => Ok(TypedExpr {
                kind: TypedExprKind::StringLit(s.as_bytes().to_vec()),
                ty: Type::String,
                span: expr.span,
            }),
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
                let (ty, tv, ev) = match (then_reach, else_reach) {
                    (false, true) => {
                        let ty = else_val.ty;
                        let mut tv = then_val;
                        tv.ty = ty;
                        (ty, tv, else_val)
                    }
                    (true, false) => {
                        let ty = then_val.ty;
                        let mut ev = else_val;
                        ev.ty = ty;
                        (ty, then_val, ev)
                    }
                    (false, false) => {
                        let ty = hint.unwrap_or(Type::Unit);
                        let mut tv = then_val;
                        let mut ev = else_val;
                        tv.ty = ty;
                        ev.ty = ty;
                        (ty, tv, ev)
                    }
                    (true, true) => {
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
                        (ty, tv, ev)
                    }
                };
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
        Stmt::TupleDestruct { span, .. } => *span,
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
