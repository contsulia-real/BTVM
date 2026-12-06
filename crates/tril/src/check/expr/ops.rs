use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(super) fn check_unary_or_cast_expr(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
        consume: bool,
    ) -> Result<TypedExpr, CompileError> {
        match &expr.kind {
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
                    if consume && self.checker.types.is_move(pdef.elem) {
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
                        if let Some(sigs) = self.checker.lookup_operator_impl(
                            inner_typed.ty,
                            NEG,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.mono_depth,
                            expr.span,
                        )? {
                            if self.in_global_init {
                                return Err(CompileError::new(
                                    expr.span,
                                    "function calls are not allowed in global initializers",
                                ));
                            }
                            return self.check_call_with_args(
                                &sigs[0],
                                "neg",
                                &[inner.as_ref()],
                                Some(inner_typed),
                                expr.span,
                            );
                        }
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
            _ => unreachable!("non-unary/cast expr"),
        }
    }

    pub(in crate::check) fn check_binary(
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
                let Some(common) = lt.ty.unify_numeric(rt.ty) else {
                    if lt.ty == rt.ty {
                        let iface = match op {
                            BinaryOp::Add => ADD,
                            BinaryOp::Sub => SUB,
                            BinaryOp::Mul => MUL,
                            BinaryOp::Div => DIV,
                            BinaryOp::Mod => MOD,
                            _ => unreachable!(),
                        };
                        if let Some(sigs) = self.checker.lookup_operator_impl(
                            lt.ty,
                            iface,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.mono_depth,
                            span,
                        )? {
                            if self.in_global_init {
                                return Err(CompileError::new(
                                    span,
                                    "function calls are not allowed in global initializers",
                                ));
                            }
                            self.hold_expr_borrows(&lt);
                            self.hold_expr_borrows(&rt);
                            return Ok(TypedExpr {
                                kind: TypedExprKind::Call {
                                    func: sigs[0].id,
                                    args: vec![lt, rt],
                                },
                                ty: sigs[0].return_type,
                                span,
                            });
                        }
                    }
                    return Err(CompileError::new(
                        span,
                        format!(
                            "incompatible operand types `{}` and `{}`",
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
                        ),
                    ));
                };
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
                let Some(common) = lt.ty.unify_numeric(rt.ty) else {
                    if lt.ty == rt.ty
                        && let Some(sigs) = self.checker.lookup_operator_impl(
                            lt.ty,
                            ORD,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.mono_depth,
                            span,
                        )?
                    {
                        if self.in_global_init {
                            return Err(CompileError::new(
                                span,
                                "function calls are not allowed in global initializers",
                            ));
                        }
                        let idx = match op {
                            BinaryOp::Lt => 1,
                            BinaryOp::Le => 2,
                            BinaryOp::Gt => 3,
                            BinaryOp::Ge => 4,
                            _ => unreachable!(),
                        };
                        self.hold_expr_borrows(&lt);
                        self.hold_expr_borrows(&rt);
                        return Ok(TypedExpr {
                            kind: TypedExprKind::Call {
                                func: sigs[idx].id,
                                args: vec![lt, rt],
                            },
                            ty: Type::Bool,
                            span,
                        });
                    }
                    return Err(CompileError::new(
                        span,
                        format!(
                            "cannot order `{}` and `{}`",
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
                        ),
                    ));
                };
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
                    if e1 == e2
                        && let Some(sigs) = self.checker.lookup_operator_impl(
                            lt.ty,
                            EQ,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.mono_depth,
                            span,
                        )?
                    {
                        if self.in_global_init {
                            return Err(CompileError::new(
                                span,
                                "function calls are not allowed in global initializers",
                            ));
                        }
                        let idx = usize::from(op == BinaryOp::Ne);
                        self.hold_expr_borrows(&lt);
                        self.hold_expr_borrows(&rt);
                        return Ok(TypedExpr {
                            kind: TypedExprKind::Call {
                                func: sigs[idx].id,
                                args: vec![lt, rt],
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
                let Some(common) = lt.ty.unify_numeric(rt.ty) else {
                    if lt.ty == rt.ty
                        && let Some(sigs) = self.checker.lookup_operator_impl(
                            lt.ty,
                            EQ,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.mono_depth,
                            span,
                        )?
                    {
                        if self.in_global_init {
                            return Err(CompileError::new(
                                span,
                                "function calls are not allowed in global initializers",
                            ));
                        }
                        let idx = usize::from(op == BinaryOp::Ne);
                        self.hold_expr_borrows(&lt);
                        self.hold_expr_borrows(&rt);
                        return Ok(TypedExpr {
                            kind: TypedExprKind::Call {
                                func: sigs[idx].id,
                                args: vec![lt, rt],
                            },
                            ty: Type::Bool,
                            span,
                        });
                    }
                    return Err(CompileError::new(
                        span,
                        format!(
                            "cannot compare `{}` and `{}`",
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
                        ),
                    ));
                };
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
                if let (Type::Vec(lv), Type::Vec(rv)) = (lt.ty, rt.ty)
                    && lv == rv
                    && self.checker.types.vecs[lv.0].elem == Type::Trit
                {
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
}
