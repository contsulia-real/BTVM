use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    #[inline(never)]
    pub(in crate::check) fn check_iface_call(
        &mut self,
        receiver: TypedExpr,
        iface_id: crate::types::IfaceId,
        is_var: bool,
        name: &str,
        args: &[Expr],
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let iface = &self.checker.types.ifaces[iface_id.0];
        let (method_idx, method) = iface
            .methods
            .iter()
            .enumerate()
            .find(|(_, m)| m.name == name)
            .ok_or_else(|| {
                CompileError::new(
                    span,
                    format!("interface '{}' has no method '{name}'", iface.name),
                )
            })?;
        match method.self_mode {
            Some(SelfParam::Val) => {}
            Some(SelfParam::Var) if is_var => {}
            Some(SelfParam::Var) => {
                return Err(CompileError::new(
                    span,
                    "var self method requires a mutable interface view",
                ));
            }
            _ => {
                return Err(CompileError::new(
                    span,
                    "method cannot be called through an interface view",
                ));
            }
        }
        let params: Vec<_> = method
            .params
            .iter()
            .map(|&(mode, ty)| (mode, String::new(), ty))
            .collect();
        let is_variadic = method.is_variadic;
        let ty = method.return_type;
        let mut_self = method.self_mode == Some(SelfParam::Var);
        if mut_self
            && (Self::is_slice_element(&receiver)
                || self
                    .expr_origins(&receiver)
                    .iter()
                    .any(|o| o.from_readonly_slice))
        {
            return Err(CompileError::new(
                span,
                "cannot mutably borrow a variadic slice element",
            ));
        }
        let arg_exprs = args.iter().collect::<Vec<_>>();
        let recv_path = self.extract_path_from_typed_expr(&receiver);
        if let Some(path) = &recv_path {
            if mut_self {
                self.check_exclusive_borrow(path, span, "mutably call")?;
            } else {
                self.check_shared_borrow(path, span)?;
            }
        }
        let recv_origins = self.receiver_origins(&receiver);
        self.hold_origins(&recv_origins, receiver.span);
        let args =
            self.check_call_args(None, &params, is_variadic, name, &arg_exprs, None, span)?;
        self.propagate_receiver_borrows(&recv_origins, recv_path.as_ref(), mut_self, &args, span)?;
        Ok(TypedExpr {
            kind: TypedExprKind::IfaceCall {
                receiver: Box::new(receiver),
                iface_id,
                method_idx,
                args,
            },
            ty,
            span,
        })
    }

    #[inline(never)]
    pub(in crate::check) fn check_iface_cast(
        &mut self,
        inner: TypedExpr,
        iface_id: crate::types::IfaceId,
        is_var: bool,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let ty = Type::IfaceView(iface_id, is_var);
        if matches!(inner.ty, Type::IfaceView(..)) {
            return self.coerce_to(inner, ty, span);
        }
        if is_var {
            self.validate_mutable_lvalue_from_typed(&inner)?;
        } else if let Some(path) = self.extract_path_from_typed_expr(&inner) {
            self.check_shared_borrow(&path, span)?;
        }
        let methods = self.checker.require_iface_impl(
            inner.ty,
            iface_id,
            ModuleId(self.scope.mod_id),
            self.all_scopes,
            self.mono_depth,
            span,
        )?;
        let vtable_id = self.checker.types.intern_vtable(
            inner.ty,
            iface_id,
            methods.iter().map(|m| m.id.0).collect(),
        );
        Ok(TypedExpr {
            kind: TypedExprKind::MakeIfaceView {
                expr: Box::new(inner),
                vtable_id,
                is_var,
            },
            ty,
            span,
        })
    }

    pub(in crate::check) fn finish_cmp3(
        &self,
        lt: TypedExpr,
        rt: TypedExpr,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if !lt.ty.is_int() || !rt.ty.is_int() {
            return Err(CompileError::new(
                span,
                format!(
                    "`cmp` requires balanced integer operands, found `{}` and `{}`",
                    self.checker.types.type_name(lt.ty),
                    self.checker.types.type_name(rt.ty)
                ),
            ));
        }
        let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
            CompileError::new(
                span,
                format!(
                    "incompatible operand types `{}` and `{}` for `cmp`",
                    self.checker.types.type_name(lt.ty),
                    self.checker.types.type_name(rt.ty)
                ),
            )
        })?;
        let l_span = lt.span;
        let r_span = rt.span;
        let l = self.coerce_to(lt, common, l_span)?;
        let r = self.coerce_to(rt, common, r_span)?;
        Ok(TypedExpr {
            kind: TypedExprKind::Cmp3 {
                lhs: Box::new(l),
                rhs: Box::new(r),
            },
            ty: Type::Trit,
            span,
        })
    }

    pub(in crate::check) fn check_cmp3(
        &mut self,
        lhs: &Expr,
        rhs: &Expr,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let (lt, rt) = if Self::is_untyped_literal(lhs) && !Self::is_untyped_literal(rhs) {
            let r = self.check_expr(rhs, None)?;
            let l = self.check_expr(lhs, Some(r.ty))?;
            (l, r)
        } else if !Self::is_untyped_literal(lhs) && Self::is_untyped_literal(rhs) {
            let l = self.check_expr(lhs, None)?;
            let r = self.check_expr(rhs, Some(l.ty))?;
            (l, r)
        } else {
            let l = self.check_expr(lhs, None)?;
            let r = self.check_expr(rhs, None)?;
            (l, r)
        };
        self.finish_cmp3(lt, rt, span)
    }

    pub(in crate::check) fn check_cmp3_from_lhs(
        &mut self,
        lt: TypedExpr,
        rhs: &Expr,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let r_hint = if Self::is_untyped_literal(rhs) {
            Some(lt.ty)
        } else {
            None
        };
        let rt = self.check_expr(rhs, r_hint)?;
        self.finish_cmp3(lt, rt, span)
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(in crate::check) fn check_method_call(
        &mut self,
        recv_expr: &Expr,
        method: &str,
        explicit_args: &[Expr],
        generics: &[TypeArg],
        hint: Option<Type>,
        span: Span,
        is_infix: bool,
    ) -> Result<TypedExpr, CompileError> {
        if method == "cmp"
            && generics.is_empty()
            && explicit_args.len() == 1
            && Self::is_untyped_literal(recv_expr)
        {
            return self.check_cmp3(recv_expr, &explicit_args[0], span);
        }
        let recv_is_move = matches!(unwrap_parens(recv_expr).kind, ExprKind::Move(_));
        let recv_typed = if recv_is_move {
            self.check_expr_consume(recv_expr, None)?
        } else {
            self.check_expr(recv_expr, None)?
        };
        self.check_method_call_on_receiver(
            recv_expr,
            recv_typed,
            recv_is_move,
            method,
            explicit_args,
            generics,
            hint,
            span,
            is_infix,
        )
    }
}
