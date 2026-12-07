use super::*;

impl FnChecker<'_, '_> {
    fn path_has_readonly_slice(&self, path: &PlacePath) -> bool {
        self.init.borrows.var_borrows.iter().any(|(slot, origins)| {
            paths_overlap(slot, path) && origins.iter().any(|o| o.from_readonly_slice)
        })
    }

    pub(in crate::check) fn check_view_copy(&self, expr: &TypedExpr) -> Result<(), CompileError> {
        if !self.checker.types.is_move(expr.ty)
            && self.checker.types.contains_var_iface_view(expr.ty)
            && !Self::is_slice_element(expr)
            && let Some(path) = self.extract_path_from_typed_expr(expr)
            && !self.path_has_readonly_slice(&path)
        {
            self.check_exclusive_borrow(&path, expr.span, "copy mutable view")?;
        }
        Ok(())
    }

    /// Look up the child's snapshot before consulting current variable state.
    pub(in crate::check) fn expr_origins(&self, expr: &TypedExpr) -> Origins {
        if !self.checker.types.contains_iface_view(expr.ty) {
            return Vec::new();
        }
        if let Some(origins) =
            self.expr_borrows
                .last_borrows
                .get(&(expr.span.start, expr.span.end, expr.ty))
        {
            return origins.clone();
        }
        self.derive_origins(expr)
    }

    #[inline(never)]
    fn derive_origins(&self, expr: &TypedExpr) -> Origins {
        use TypedExprKind::*;
        let mut origins = Vec::new();
        let is_move_expr = matches!(expr.kind, Move { .. });
        if let Some(path) = self
            .extract_path_from_typed_expr(expr)
            .or_else(|| match expr.kind {
                Move { id } => Some((id, false).into()),
                _ => None,
            })
        {
            for (slot, stored) in &self.init.borrows.var_borrows {
                if paths_overlap(slot, &path) {
                    union_into(&mut origins, stored.iter().cloned());
                }
            }
            if !is_move_expr
                && self.checker.types.contains_var_iface_view(expr.ty)
                && !Self::is_slice_element(expr)
                && !origins.iter().any(|o| o.from_readonly_slice)
            {
                // Copying a place that holds a mutable interface view (directly or inside
                // a composite) locks its slot as an exclusive source, while preserving
                // incoming by-value parameter lifetimes out of the frame.
                let (id, global) = path.root;
                let min_depth = if !global
                    && path.steps.is_empty()
                    && self.locals[id.0].is_param
                    && !self.locals[id.0].is_var
                    && !self.locals[id.0].is_move_param
                {
                    1
                } else {
                    self.root_depth(path.root)
                };
                union_into(
                    &mut origins,
                    [BorrowOrigin {
                        min_depth,
                        path: Some(path),
                        exclusive: true,
                        from_readonly_slice: false,
                        from_call: None,
                        incoming_param: None,
                    }],
                );
            }
            return origins;
        }
        let mut add = |e: &TypedExpr| union_into(&mut origins, self.expr_origins(e));
        match &expr.kind {
            Cast { expr: source, .. } if matches!(expr.ty, Type::IfaceView(_, false)) => {
                origins = self.expr_origins(source);
                for origin in &mut origins {
                    origin.exclusive = false;
                }
            }
            MakeIfaceView { expr, is_var, .. } => {
                add(expr);
                let path = self.extract_path_from_typed_expr(expr);
                let min_depth = path
                    .as_ref()
                    .map_or(usize::MAX, |p| self.root_depth(p.root));
                union_into(
                    &mut origins,
                    [BorrowOrigin {
                        path,
                        from_call: None,
                        incoming_param: None,
                        min_depth,
                        exclusive: *is_var,
                        from_readonly_slice: false,
                    }],
                );
            }
            MakeClosure { captures, .. } => {
                for (place, cap_is_var) in captures {
                    if let TypedPlaceRoot::Var { id, is_global } = place.root {
                        let p = PlacePath {
                            root: (id, is_global),
                            steps: Vec::new(),
                        };
                        let min_depth = self.root_depth(p.root);
                        union_into(
                            &mut origins,
                            [BorrowOrigin {
                                path: Some(p),
                                from_call: None,
                                incoming_param: None,
                                min_depth,
                                exclusive: *cap_is_var,
                                from_readonly_slice: false,
                            }],
                        );
                    }
                }
            }
            IfaceCall { receiver, args, .. }
            | ClosureCall {
                callee: receiver,
                args,
                ..
            } => {
                add(receiver);
                args.iter().for_each(add);
            }
            MakeSlice { elems: args, .. }
            | Call { args, .. }
            | VecLit { elems: args, .. }
            | ListOp { args, .. } => args.iter().for_each(add),
            StructLit { fields, .. } | EnumConstruct { args: fields, .. } => {
                for (_, value) in fields {
                    add(value);
                }
            }
            UnsafeBlock {
                val: Some(value), ..
            }
            | Cast { expr: value, .. }
            | Try { expr: value, .. }
            | VecRepeat { value, .. }
            | FieldAccess { base: value, .. }
            | Index { target: value, .. }
            | SpreadSlice { source: value, .. }
            | SliceIndex { slice: value, .. }
            | ListIndex { target: value, .. } => add(value),
            IfExpr {
                then_val, else_val, ..
            } => {
                add(then_val);
                add(else_val);
            }
            MatchExpr { arms, .. } => {
                for arm in arms {
                    if let Some(value) = &arm.result {
                        add(value);
                    }
                }
            }
            _ => {}
        }
        if let Some(call) = BorrowCall::from_expr(expr) {
            origins.push(BorrowOrigin {
                path: None,
                from_call: Some(call),
                incoming_param: None,
                exclusive: !matches!(expr.ty, Type::IfaceView(_, false)),
                from_readonly_slice: false,
                min_depth: 0,
            });
        }
        origins
    }

    #[inline(never)]
    pub(in crate::check) fn check_expr_ctx_inner(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
        consume: bool,
        check_borrow: bool,
    ) -> Result<TypedExpr, CompileError> {
        let saved = self.active_borrows.len();
        let typed = self.type_check_expr(expr, hint, consume, check_borrow);
        self.active_borrows.truncate(saved);
        let typed = typed?;
        self.record_global_call(&typed);
        if consume && !matches!(hint, Some(Type::IfaceView(_, false))) {
            self.check_view_copy(&typed)?;
        }
        match &typed.kind {
            TypedExprKind::MakeIfaceView {
                expr: source,
                is_var,
                ..
            } => {
                if let Some(path) = self.extract_path_from_typed_expr(source) {
                    if *is_var {
                        self.check_exclusive_borrow(&path, source.span, "mutably borrow")?;
                    } else {
                        self.check_shared_borrow(&path, source.span)?;
                    }
                }
            }
            TypedExprKind::ListOp {
                op:
                    ListOp::Push
                    | ListOp::TryPush
                    | ListOp::Insert
                    | ListOp::ExtendMove
                    | ListOp::ExtendCopy,
                args,
                ..
            } => {
                let val_idx = if matches!(
                    typed.kind,
                    TypedExprKind::ListOp {
                        op: ListOp::Insert,
                        ..
                    }
                ) {
                    2
                } else {
                    1
                };
                if self.checker.types.contains_iface_view(args[val_idx].ty) {
                    let receiver = self.extract_path_from_typed_expr(&args[0]);
                    let origins = self.expr_origins(&args[val_idx]);
                    if receiver.as_ref().is_some_and(|recv| {
                        origins
                            .iter()
                            .any(|o| o.path.as_ref().is_some_and(|p| paths_overlap(p, recv)))
                    }) {
                        return Err(CompileError::new(
                            args[val_idx].span,
                            "cannot grow a list while borrowing its storage",
                        ));
                    }
                    self.store_origins(receiver, true, origins, args[val_idx].span)?;
                }
            }
            TypedExprKind::ListOp {
                op: ListOp::Clear,
                args,
                ..
            } => {
                if let Some(path) = self.extract_path_from_typed_expr(&args[0]) {
                    self.store_origins(Some(path), false, Vec::new(), typed.span)?;
                }
            }
            TypedExprKind::Try {
                expr: source,
                err_ty,
                ..
            } => {
                if self.checker.types.contains_iface_view(*err_ty) {
                    let origins = self.expr_origins(source);
                    self.validate_escape(&origins, 1, source.span)?;
                    self.record_global_return(&origins);
                    self.record_exit_var_param_clears(Some(source.as_ref()));
                } else {
                    self.record_exit_var_param_clears(None);
                }
            }
            _ => {}
        }
        if self.checker.types.contains_iface_view(typed.ty) {
            let origins = self.derive_origins(&typed);
            self.expr_borrows
                .last_borrows
                .insert((typed.span.start, typed.span.end, typed.ty), origins);
        }
        Ok(typed)
    }
}
