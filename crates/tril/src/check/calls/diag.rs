use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    fn diag_loc_label(&self, span: Span) -> String {
        let file = self
            .checker
            .module_sources
            .get(self.scope.mod_id)
            .map(|(p, _)| p.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("<input>");
        format!("{file}:{}", span.line)
    }

    fn diag_str_lit(text: &str, span: Span) -> TypedExpr {
        TypedExpr {
            kind: TypedExprKind::StringLit(text.as_bytes().to_vec()),
            ty: Type::String,
            span,
        }
    }

    fn diag_concat(lhs: TypedExpr, rhs: TypedExpr, span: Span) -> TypedExpr {
        if let (TypedExprKind::StringLit(lb), TypedExprKind::StringLit(rb)) = (&lhs.kind, &rhs.kind)
        {
            let mut out = lb.clone();
            out.extend_from_slice(rb);
            return TypedExpr {
                kind: TypedExprKind::StringLit(out),
                ty: Type::String,
                span,
            };
        }
        TypedExpr {
            kind: TypedExprKind::StringOp {
                op: StringOp::Concat,
                args: vec![lhs, rhs],
            },
            ty: Type::String,
            span,
        }
    }

    fn check_diag_msg_expr(&mut self, expr: &Expr) -> Result<TypedExpr, CompileError> {
        let saved_init = self.init.clone();
        let saved_reach = self.reachable;
        let res = (|| -> Result<TypedExpr, CompileError> {
            let checked = self.check_expr(expr, Some(Type::String))?;
            if checked.ty != Type::String {
                return Err(CompileError::new(
                    expr.span,
                    format!(
                        "diagnostic message must be `string`, found `{}`",
                        self.checker.types.type_name(checked.ty)
                    ),
                ));
            }
            self.hold_expr_borrows(&checked);
            Ok(checked)
        })();
        self.init = saved_init;
        self.reachable = saved_reach;
        res
    }

    pub(super) fn check_panic_builtin(
        &mut self,
        args: &[Expr],
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if args.len() != 1 {
            return Err(CompileError::new(
                span,
                format!(
                    "`panic` expects 1 argument (msg: string), found {}",
                    args.len()
                ),
            ));
        }
        let msg = self.check_expr(&args[0], Some(Type::String))?;
        if msg.ty != Type::String {
            return Err(CompileError::new(
                args[0].span,
                format!(
                    "`panic` message must be `string`, found `{}`",
                    self.checker.types.type_name(msg.ty)
                ),
            ));
        }
        self.hold_expr_borrows(&msg);
        let loc = self.diag_loc_label(span);
        let prefix = Self::diag_str_lit(&format!("panic at {loc}: "), span);
        let full = Self::diag_concat(
            Self::diag_concat(prefix, msg, span),
            Self::diag_str_lit("\n", span),
            span,
        );
        self.reachable = false;
        Ok(TypedExpr {
            kind: TypedExprKind::Panic {
                msg: Box::new(full),
                trap_code: -100,
            },
            ty: hint.unwrap_or(Type::Unit),
            span,
        })
    }

    pub(super) fn check_assert_builtin(
        &mut self,
        args: &[Expr],
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if args.len() != 1 && args.len() != 2 {
            return Err(CompileError::new(
                span,
                format!(
                    "`assert` expects 1 or 2 arguments (cond[, msg]), found {}",
                    args.len()
                ),
            ));
        }
        let cond = self.check_expr(&args[0], Some(Type::Bool))?;
        if cond.ty != Type::Bool {
            return Err(CompileError::new(
                args[0].span,
                format!(
                    "`assert` condition must be `bool`, found `{}`",
                    self.checker.types.type_name(cond.ty)
                ),
            ));
        }
        self.hold_expr_borrows(&cond);
        let loc = self.diag_loc_label(span);
        let fail_msg = if args.len() == 2 {
            let msg = self.check_diag_msg_expr(&args[1])?;
            Self::diag_concat(
                Self::diag_concat(
                    Self::diag_str_lit(&format!("assertion failed at {loc}: "), span),
                    msg,
                    span,
                ),
                Self::diag_str_lit("\n", span),
                span,
            )
        } else {
            Self::diag_str_lit(&format!("assertion failed at {loc}\n"), span)
        };
        Ok(TypedExpr {
            kind: TypedExprKind::Assert {
                cond: Box::new(cond),
                fail_msg: Box::new(fail_msg),
                trap_code: -101,
            },
            ty: Type::Unit,
            span,
        })
    }

    pub(super) fn check_assert_eq_builtin(
        &mut self,
        args: &[Expr],
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if args.len() != 2 && args.len() != 3 {
            return Err(CompileError::new(
                span,
                format!(
                    "`assert_eq` expects 2 or 3 arguments (left, right[, msg]), found {}",
                    args.len()
                ),
            ));
        }
        let lhs = &args[0];
        let rhs = &args[1];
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
            let guard_path = if self.checker.types.is_move(l.ty) {
                self.extract_path_from_typed_expr(&l)
            } else {
                None
            };
            let r =
                self.with_borrow_guard(guard_path, false, "assert_eq left", lhs.span, |this| {
                    this.check_expr(rhs, Some(l.ty))
                })?;
            (l, r)
        } else {
            let l = self.check_expr(lhs, None)?;
            let guard_path = if self.checker.types.is_move(l.ty) {
                self.extract_path_from_typed_expr(&l)
            } else {
                None
            };
            let r =
                self.with_borrow_guard(guard_path, false, "assert_eq left", lhs.span, |this| {
                    this.check_expr(rhs, None)
                })?;
            (l, r)
        };

        let (lt, rt, cmp_func) = if (lt.ty == Type::String && rt.ty == Type::String)
            || (lt.ty == Type::Bool && rt.ty == Type::Bool)
        {
            (lt, rt, None)
        } else if let (Type::Ptr(p1), Type::Ptr(p2)) = (lt.ty, rt.ty) {
            let pd1 = &self.checker.types.ptrs[p1.0];
            let pd2 = &self.checker.types.ptrs[p2.0];
            if pd1.elem != pd2.elem {
                return Err(CompileError::new(
                    span,
                    format!(
                        "cannot compare pointers of different pointee types `{}` and `{}` in `assert_eq`",
                        self.checker.types.type_name(lt.ty),
                        self.checker.types.type_name(rt.ty)
                    ),
                ));
            }
            (lt, rt, None)
        } else if let (Type::Enum(e1), Type::Enum(e2)) = (lt.ty, rt.ty) {
            if e1 == e2 && self.checker.types.is_unit_only_enum(e1) {
                (lt, rt, None)
            } else if e1 == e2
                && let Some(sigs) = self.checker.lookup_operator_impl(
                    lt.ty,
                    EQ,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.mono_depth,
                    span,
                )?
            {
                (lt, rt, Some(sigs[0].id))
            } else {
                return Err(CompileError::new(
                    span,
                    format!(
                        "cannot compare `{}` and `{}` in `assert_eq`",
                        self.checker.types.type_name(lt.ty),
                        self.checker.types.type_name(rt.ty)
                    ),
                ));
            }
        } else if (lt.ty == Type::Bool) != (rt.ty == Type::Bool) {
            return Err(CompileError::new(
                span,
                format!(
                    "`bool` cannot be compared with `{}` in `assert_eq`",
                    if lt.ty == Type::Bool {
                        self.checker.types.type_name(rt.ty)
                    } else {
                        self.checker.types.type_name(lt.ty)
                    }
                ),
            ));
        } else if let Some(common) = lt.ty.unify_numeric(rt.ty) {
            let l = self.coerce_to(lt, common, lhs.span)?;
            let r = self.coerce_to(rt, common, rhs.span)?;
            (l, r, None)
        } else if lt.ty == rt.ty
            && let Some(sigs) = self.checker.lookup_operator_impl(
                lt.ty,
                EQ,
                ModuleId(self.scope.mod_id),
                self.all_scopes,
                self.mono_depth,
                span,
            )?
        {
            (lt, rt, Some(sigs[0].id))
        } else {
            return Err(CompileError::new(
                span,
                format!(
                    "cannot compare `{}` and `{}` in `assert_eq`",
                    self.checker.types.type_name(lt.ty),
                    self.checker.types.type_name(rt.ty)
                ),
            ));
        };

        self.hold_expr_borrows(&lt);
        self.hold_expr_borrows(&rt);
        let msg = if args.len() == 3 {
            Some(Box::new(self.check_diag_msg_expr(&args[2])?))
        } else {
            None
        };
        let display_func = if lt.ty == Type::String {
            None
        } else {
            self.checker
                .require_iface_impl(
                    lt.ty,
                    DISPLAY,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.mono_depth,
                    span,
                )
                .ok()
                .map(|sigs| sigs[0].id)
        };
        let loc = self.diag_loc_label(span);
        Ok(TypedExpr {
            kind: TypedExprKind::AssertEq(AssertEqCheck {
                lhs: Box::new(lt),
                rhs: Box::new(rt),
                cmp_func,
                display_func,
                prefix: format!("assertion `left == right` failed at {loc}"),
                msg,
                trap_code: -102,
            }),
            ty: Type::Unit,
            span,
        })
    }
}
