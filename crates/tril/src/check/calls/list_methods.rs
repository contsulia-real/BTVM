use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_list_extra_method(
        &mut self,
        recv_typed: TypedExpr,
        recv_is_move: bool,
        lid: ListId,
        elem_ty: Type,
        method: &str,
        explicit_args: &[Expr],
        span: Span,
        is_infix: bool,
    ) -> Result<Option<TypedExpr>, CompileError> {
        if self.in_global_init {
            return Err(CompileError::new(
                span,
                format!("`list.{method}()` cannot be used inside global initializers"),
            ));
        }
        let list_ty = recv_typed.ty;
        let require_var_recv = |this: &Self| -> Result<Option<PlacePath>, CompileError> {
            if recv_is_move {
                return Err(CompileError::new(
                    span,
                    format!("cannot pass `move` to mutable `var self` method `list.{method}`"),
                ));
            }
            this.validate_mutable_lvalue_from_typed(&recv_typed)
        };
        let check_i27_arg =
            |this: &mut Self, arg: &Expr, label: &str| -> Result<TypedExpr, CompileError> {
                let v = this.check_expr(arg, Some(Type::I27))?;
                if !v.ty.is_int() {
                    return Err(CompileError::new(
                        arg.span,
                        format!(
                            "`list.{method}` {label} must be a balanced integer, found `{}`",
                            this.checker.types.type_name(v.ty)
                        ),
                    ));
                }
                this.coerce_to(v, Type::I27, arg.span)
            };

        match method {
            "insert" => {
                let recv_path = require_var_recv(self)?;
                if is_infix || explicit_args.len() != 2 {
                    return Err(CompileError::new(
                        span,
                        "`list.insert(index, value)` expects 2 arguments",
                    ));
                }
                let (idx, item) = self.with_borrow_guard(
                    recv_path.clone(),
                    true,
                    "list insert receiver",
                    span,
                    |this| {
                        let idx = check_i27_arg(this, &explicit_args[0], "index")?;
                        let item = this.check_expr_consume(&explicit_args[1], Some(elem_ty))?;
                        let item = this.coerce_to(item, elem_ty, explicit_args[1].span)?;
                        Ok((idx, item))
                    },
                )?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Insert,
                        list_id: lid,
                        args: vec![recv_typed, idx, item],
                    },
                    ty: Type::Unit,
                    span,
                }))
            }
            "remove" => {
                let recv_path = require_var_recv(self)?;
                if is_infix || explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        "`list.remove(index)` expects 1 argument",
                    ));
                }
                let idx = self.with_borrow_guard(
                    recv_path.clone(),
                    true,
                    "list remove receiver",
                    span,
                    |this| check_i27_arg(this, &explicit_args[0], "index"),
                )?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Remove,
                        list_id: lid,
                        args: vec![recv_typed, idx],
                    },
                    ty: elem_ty,
                    span,
                }))
            }
            "swap" => {
                let recv_path = require_var_recv(self)?;
                if is_infix || explicit_args.len() != 2 {
                    return Err(CompileError::new(
                        span,
                        "`list.swap(i, j)` expects 2 arguments",
                    ));
                }
                let (i, j) = self.with_borrow_guard(
                    recv_path.clone(),
                    true,
                    "list swap receiver",
                    span,
                    |this| {
                        let i = check_i27_arg(this, &explicit_args[0], "first index")?;
                        let j = check_i27_arg(this, &explicit_args[1], "second index")?;
                        Ok((i, j))
                    },
                )?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Swap,
                        list_id: lid,
                        args: vec![recv_typed, i, j],
                    },
                    ty: Type::Unit,
                    span,
                }))
            }
            "reserve" => {
                let recv_path = require_var_recv(self)?;
                if is_infix || explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        "`list.reserve(additional)` expects 1 argument",
                    ));
                }
                let add = self.with_borrow_guard(
                    recv_path.clone(),
                    true,
                    "list reserve receiver",
                    span,
                    |this| check_i27_arg(this, &explicit_args[0], "capacity"),
                )?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Reserve,
                        list_id: lid,
                        args: vec![recv_typed, add],
                    },
                    ty: Type::Unit,
                    span,
                }))
            }
            "clone" => {
                if recv_is_move {
                    return Err(CompileError::new(
                        span,
                        "cannot pass `move` to borrowed `self` method `list.clone`",
                    ));
                }
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`list.clone()` takes 0 arguments"));
                }
                if !self.checker.types.is_move(elem_ty) {
                    return Ok(Some(TypedExpr {
                        kind: TypedExprKind::ListOp {
                            op: ListOp::Clone,
                            list_id: lid,
                            args: vec![recv_typed],
                        },
                        ty: list_ty,
                        span,
                    }));
                }
                let sigs = self.checker.require_iface_impl(
                    list_ty,
                    CLONE,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.mono_depth,
                    span,
                )?;
                self.hold_expr_borrows(&recv_typed);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::Call {
                        func: sigs[0].id,
                        args: vec![recv_typed],
                    },
                    ty: list_ty,
                    span,
                }))
            }
            "extend" => {
                let recv_path = require_var_recv(self)?;
                if is_infix || explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        "`list.extend(other)` expects 1 argument",
                    ));
                }
                let other_arg = &explicit_args[0];
                let explicit_move = matches!(unwrap_parens(other_arg).kind, ExprKind::Move(_));
                let (other_typed, is_rvalue) = self.with_borrow_guard(
                    recv_path.clone(),
                    true,
                    "list extend receiver",
                    span,
                    |this| {
                        let raw = if explicit_move {
                            this.check_expr_consume(other_arg, Some(list_ty))?
                        } else {
                            this.check_expr(other_arg, Some(list_ty))?
                        };
                        let coerced = this.coerce_to(raw, list_ty, other_arg.span)?;
                        let is_rv =
                            explicit_move || this.extract_path_from_typed_expr(&coerced).is_none();
                        Ok((coerced, is_rv))
                    },
                )?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                if is_rvalue {
                    return Ok(Some(TypedExpr {
                        kind: TypedExprKind::ListOp {
                            op: ListOp::ExtendMove,
                            list_id: lid,
                            args: vec![recv_typed, other_typed],
                        },
                        ty: Type::Unit,
                        span,
                    }));
                }
                if !self.checker.types.is_move(elem_ty) {
                    return Ok(Some(TypedExpr {
                        kind: TypedExprKind::ListOp {
                            op: ListOp::ExtendCopy,
                            list_id: lid,
                            args: vec![recv_typed, other_typed],
                        },
                        ty: Type::Unit,
                        span,
                    }));
                }
                let elem_clone_sigs = self.checker.require_iface_impl(
                    elem_ty,
                    CLONE,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.mono_depth,
                    span,
                )?;
                let helper = self.get_or_build_list_extend_clone(
                    lid,
                    list_ty,
                    elem_ty,
                    elem_clone_sigs[0].id,
                );
                self.hold_expr_borrows(&recv_typed);
                self.hold_expr_borrows(&other_typed);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::Call {
                        func: helper.id,
                        args: vec![recv_typed, other_typed],
                    },
                    ty: Type::Unit,
                    span,
                }))
            }
            _ => Ok(None),
        }
    }

    pub(super) fn ensure_recv_still_live(
        &self,
        recv_path: Option<PlacePath>,
        method: &str,
        span: Span,
    ) -> Result<(), CompileError> {
        if self.reachable
            && let Some(PlacePath {
                root: (id, false), ..
            }) = recv_path
            && !self.init.must_live.contains(&id)
        {
            return Err(CompileError::new(
                span,
                format!("list receiver was moved while evaluating `list.{method}` arguments"),
            ));
        }
        Ok(())
    }

    fn get_or_build_list_extend_clone(
        &mut self,
        lid: ListId,
        list_ty: Type,
        elem_ty: Type,
        elem_clone_id: FuncId,
    ) -> FuncSig {
        let key = (lid, "extend_clone", None, None);
        if let Some(sig) = self.checker.list_hof_cache.get(&key) {
            return sig.clone();
        }
        let span = Span::default();
        let id = FuncId(self.checker.funcs.len());
        let self_vid = VarId(0);
        let other_vid = VarId(1);
        let n_vid = VarId(2);
        let i_vid = VarId(3);
        let elem_w = self.checker.types.lists[lid.0].elem_width_trits;

        let locals = vec![
            TypedVar {
                id: self_vid,
                name: "self".into(),
                ty: list_ty,
                is_param: true,
                is_var: true,
                is_move_param: false,
                is_borrowed_ptr: false,
            },
            TypedVar {
                id: other_vid,
                name: "other".into(),
                ty: list_ty,
                is_param: true,
                is_var: false,
                is_move_param: false,
                is_borrowed_ptr: false,
            },
            TypedVar {
                id: n_vid,
                name: "__n".into(),
                ty: Type::I27,
                is_param: false,
                is_var: false,
                is_move_param: false,
                is_borrowed_ptr: false,
            },
            TypedVar {
                id: i_vid,
                name: "__i".into(),
                ty: Type::I27,
                is_param: false,
                is_var: true,
                is_move_param: false,
                is_borrowed_ptr: false,
            },
        ];

        let var_e = |vid: VarId, ty: Type| TypedExpr {
            kind: TypedExprKind::Var {
                id: vid,
                is_global: false,
            },
            ty,
            span,
        };
        let var_p = |vid: VarId, ty: Type| TypedPlace {
            root: TypedPlaceRoot::Var {
                id: vid,
                is_global: false,
            },
            steps: Vec::new(),
            ty,
        };
        let self_e = var_e(self_vid, list_ty);
        let other_e = var_e(other_vid, list_ty);
        let n_e = var_e(n_vid, Type::I27);
        let i_e = var_e(i_vid, Type::I27);

        let elem_read = TypedExpr {
            kind: TypedExprKind::ListIndex {
                target: Box::new(other_e.clone()),
                index: Box::new(i_e.clone()),
                elem_width_trits: elem_w,
            },
            ty: elem_ty,
            span,
        };
        let cloned = TypedExpr {
            kind: TypedExprKind::Call {
                func: elem_clone_id,
                args: vec![elem_read],
            },
            ty: elem_ty,
            span,
        };

        let stmts = vec![
            TypedStmt::Assign {
                target: var_p(n_vid, Type::I27),
                value: TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Len,
                        list_id: lid,
                        args: vec![other_e],
                    },
                    ty: Type::I27,
                    span,
                },
            },
            TypedStmt::Expr(TypedExpr {
                kind: TypedExprKind::ListOp {
                    op: ListOp::Reserve,
                    list_id: lid,
                    args: vec![self_e.clone(), n_e.clone()],
                },
                ty: Type::Unit,
                span,
            }),
            TypedStmt::Assign {
                target: var_p(i_vid, Type::I27),
                value: TypedExpr {
                    kind: TypedExprKind::IntConst(0),
                    ty: Type::I27,
                    span,
                },
            },
            TypedStmt::While {
                cond: TypedExpr {
                    kind: TypedExprKind::Binary {
                        op: BinaryOp::Lt,
                        lhs: Box::new(i_e),
                        rhs: Box::new(n_e),
                    },
                    ty: Type::Bool,
                    span,
                },
                body: TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: vec![
                        TypedStmt::Expr(TypedExpr {
                            kind: TypedExprKind::ListOp {
                                op: ListOp::Push,
                                list_id: lid,
                                args: vec![self_e, cloned],
                            },
                            ty: Type::Unit,
                            span,
                        }),
                        TypedStmt::CompoundAssign {
                            target: var_p(i_vid, Type::I27),
                            op: BinaryOp::Add,
                            value: TypedExpr {
                                kind: TypedExprKind::IntConst(1),
                                ty: Type::I27,
                                span,
                            },
                        },
                    ],
                },
            },
            TypedStmt::Return { value: None },
        ];

        let symbol = format!(
            "__list_{}_extend_clone_{}",
            sanitize_symbol(&self.checker.types.type_name(elem_ty)),
            id.0
        );
        let sig = FuncSig {
            id,
            owner_mod: self.scope.mod_id,
            is_pub: true,
            symbol: symbol.clone(),
            is_variadic: false,
            params: vec![
                (ParamMode::Var, "self".into(), list_ty),
                (ParamMode::Val, "other".into(), list_ty),
            ],
            return_type: Type::Unit,
        };
        self.checker.funcs.push(Some(TypedFunc {
            id,
            symbol,
            params: vec![self_vid, other_vid],
            return_type: Type::Unit,
            locals,
            body: TypedBlock {
                owned_locals: Vec::new(),
                stmts,
            },
            extern_link: None,
            mod_id: None,
            span,
            source_file: None,
            closure_captures: Vec::new(),
        }));
        self.checker.method_targets.insert(id, list_ty);
        self.checker.list_hof_cache.insert(key, sig.clone());
        sig
    }
}
