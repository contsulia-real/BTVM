use super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(super) fn build_or_get_for_each(
        &mut self,
        lid: ListId,
        list_ty: Type,
        elem_ty: Type,
        fid: FuncTypeId,
        is_mut: bool,
    ) -> FuncSig {
        let mname = if is_mut { "for_each_mut" } else { "for_each" };
        let key = (lid, mname, None, Some(fid));
        if let Some(sig) = self.checker.list_hof_cache.get(&key) {
            return sig.clone();
        }
        let span = Span::default();
        let elem_w = self.checker.types.lists[lid.0].elem_width_trits;
        let f_ty = Type::Func(fid, true);
        let (self_v, f_v, n_v, i_v) = (VarId(0), VarId(1), VarId(2), VarId(3));
        let self_e = list_var_e(self_v, list_ty, span);
        let f_e = list_var_e(f_v, f_ty, span);
        let n_e = list_var_e(n_v, Type::I27, span);
        let i_e = list_var_e(i_v, Type::I27, span);
        let elem_e = list_index_expr(self_e.clone(), i_e.clone(), elem_ty, elem_w, span);
        let call_f = TypedExpr {
            kind: TypedExprKind::ClosureCall {
                callee: Box::new(f_e),
                func_ty: fid,
                args: vec![elem_e],
            },
            ty: Type::Unit,
            span,
        };
        let stmts = vec![
            TypedStmt::Assign {
                target: list_var_p(n_v, Type::I27),
                value: TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Len,
                        list_id: lid,
                        args: vec![self_e],
                    },
                    ty: Type::I27,
                    span,
                },
            },
            TypedStmt::Assign {
                target: list_var_p(i_v, Type::I27),
                value: int_c(0, span),
            },
            TypedStmt::While {
                cond: bin_e(BinaryOp::Lt, i_e, n_e, Type::Bool, span),
                body: TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: vec![TypedStmt::Expr(call_f), inc_stmt(i_v, span)],
                },
            },
            TypedStmt::Return { value: None },
        ];
        let self_mode = if is_mut {
            ParamMode::Var
        } else {
            ParamMode::Val
        };
        let sig = self.alloc_list_helper_fn(
            format!("__list_{mname}_{}_{}", lid.0, fid.0),
            vec![
                (self_mode, "self".into(), list_ty),
                (ParamMode::Val, "f".into(), f_ty),
            ],
            vec![
                list_typed_var(n_v, "__n", Type::I27, false, false, false),
                list_typed_var(i_v, "__i", Type::I27, false, true, false),
            ],
            Vec::new(),
            Type::Unit,
            list_ty,
            stmts,
        );
        self.checker.list_hof_cache.insert(key, sig.clone());
        sig
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_or_get_map(
        &mut self,
        lid: ListId,
        list_ty: Type,
        elem_ty: Type,
        out_lid: ListId,
        out_ty: Type,
        out_elem: Type,
        fid: FuncTypeId,
    ) -> FuncSig {
        let key = (lid, "map", Some(out_elem), Some(fid));
        if let Some(sig) = self.checker.list_hof_cache.get(&key) {
            return sig.clone();
        }
        let span = Span::default();
        let elem_w = self.checker.types.lists[lid.0].elem_width_trits;
        let f_ty = Type::Func(fid, true);
        let (self_v, f_v, out_v, n_v, i_v) = (VarId(0), VarId(1), VarId(2), VarId(3), VarId(4));
        let self_e = list_var_e(self_v, list_ty, span);
        let f_e = list_var_e(f_v, f_ty, span);
        let out_e = list_var_e(out_v, out_ty, span);
        let n_e = list_var_e(n_v, Type::I27, span);
        let i_e = list_var_e(i_v, Type::I27, span);
        let mapped = TypedExpr {
            kind: TypedExprKind::ClosureCall {
                callee: Box::new(f_e),
                func_ty: fid,
                args: vec![list_index_expr(
                    self_e.clone(),
                    i_e.clone(),
                    elem_ty,
                    elem_w,
                    span,
                )],
            },
            ty: out_elem,
            span,
        };
        let stmts = vec![
            TypedStmt::Assign {
                target: list_var_p(out_v, out_ty),
                value: TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::New,
                        list_id: out_lid,
                        args: Vec::new(),
                    },
                    ty: out_ty,
                    span,
                },
            },
            TypedStmt::Assign {
                target: list_var_p(n_v, Type::I27),
                value: TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Len,
                        list_id: lid,
                        args: vec![self_e],
                    },
                    ty: Type::I27,
                    span,
                },
            },
            TypedStmt::Expr(TypedExpr {
                kind: TypedExprKind::ListOp {
                    op: ListOp::Reserve,
                    list_id: out_lid,
                    args: vec![out_e.clone(), n_e.clone()],
                },
                ty: Type::Unit,
                span,
            }),
            TypedStmt::Assign {
                target: list_var_p(i_v, Type::I27),
                value: int_c(0, span),
            },
            TypedStmt::While {
                cond: bin_e(BinaryOp::Lt, i_e, n_e, Type::Bool, span),
                body: TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: vec![
                        TypedStmt::Expr(TypedExpr {
                            kind: TypedExprKind::ListOp {
                                op: ListOp::Push,
                                list_id: out_lid,
                                args: vec![out_e, mapped],
                            },
                            ty: Type::Unit,
                            span,
                        }),
                        inc_stmt(i_v, span),
                    ],
                },
            },
            TypedStmt::Return {
                value: Some(TypedExpr {
                    kind: TypedExprKind::Move { id: out_v },
                    ty: out_ty,
                    span,
                }),
            },
        ];
        let sig = self.alloc_list_helper_fn(
            format!("__list_map_{}_{}_{}", lid.0, out_lid.0, fid.0),
            vec![
                (ParamMode::Val, "self".into(), list_ty),
                (ParamMode::Val, "f".into(), f_ty),
            ],
            vec![
                list_typed_var(out_v, "__out", out_ty, false, true, false),
                list_typed_var(n_v, "__n", Type::I27, false, false, false),
                list_typed_var(i_v, "__i", Type::I27, false, true, false),
            ],
            vec![out_v],
            out_ty,
            list_ty,
            stmts,
        );
        self.checker.list_hof_cache.insert(key, sig.clone());
        sig
    }

    pub(super) fn build_or_get_filter(
        &mut self,
        lid: ListId,
        list_ty: Type,
        elem_ty: Type,
        fid: FuncTypeId,
        elem_clone_fn: Option<FuncId>,
    ) -> FuncSig {
        let key = (lid, "filter", None, Some(fid));
        if let Some(sig) = self.checker.list_hof_cache.get(&key) {
            return sig.clone();
        }
        let span = Span::default();
        let elem_w = self.checker.types.lists[lid.0].elem_width_trits;
        let f_ty = Type::Func(fid, true);
        let (self_v, f_v, out_v, n_v, i_v) = (VarId(0), VarId(1), VarId(2), VarId(3), VarId(4));
        let self_e = list_var_e(self_v, list_ty, span);
        let f_e = list_var_e(f_v, f_ty, span);
        let out_e = list_var_e(out_v, list_ty, span);
        let n_e = list_var_e(n_v, Type::I27, span);
        let i_e = list_var_e(i_v, Type::I27, span);
        let elem_read = list_index_expr(self_e.clone(), i_e.clone(), elem_ty, elem_w, span);
        let pred = TypedExpr {
            kind: TypedExprKind::ClosureCall {
                callee: Box::new(f_e),
                func_ty: fid,
                args: vec![elem_read.clone()],
            },
            ty: Type::Bool,
            span,
        };
        let pushed_val = if let Some(cf) = elem_clone_fn {
            TypedExpr {
                kind: TypedExprKind::Call {
                    func: cf,
                    args: vec![elem_read],
                },
                ty: elem_ty,
                span,
            }
        } else {
            elem_read
        };
        let stmts = vec![
            TypedStmt::Assign {
                target: list_var_p(out_v, list_ty),
                value: TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::New,
                        list_id: lid,
                        args: Vec::new(),
                    },
                    ty: list_ty,
                    span,
                },
            },
            TypedStmt::Assign {
                target: list_var_p(n_v, Type::I27),
                value: TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Len,
                        list_id: lid,
                        args: vec![self_e],
                    },
                    ty: Type::I27,
                    span,
                },
            },
            TypedStmt::Assign {
                target: list_var_p(i_v, Type::I27),
                value: int_c(0, span),
            },
            TypedStmt::While {
                cond: bin_e(BinaryOp::Lt, i_e, n_e, Type::Bool, span),
                body: TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: vec![
                        TypedStmt::If {
                            cond: pred,
                            then_block: TypedBlock {
                                owned_locals: Vec::new(),
                                stmts: vec![TypedStmt::Expr(TypedExpr {
                                    kind: TypedExprKind::ListOp {
                                        op: ListOp::Push,
                                        list_id: lid,
                                        args: vec![out_e, pushed_val],
                                    },
                                    ty: Type::Unit,
                                    span,
                                })],
                            },
                            else_block: None,
                        },
                        inc_stmt(i_v, span),
                    ],
                },
            },
            TypedStmt::Return {
                value: Some(TypedExpr {
                    kind: TypedExprKind::Move { id: out_v },
                    ty: list_ty,
                    span,
                }),
            },
        ];
        let sig = self.alloc_list_helper_fn(
            format!("__list_filter_{}_{}", lid.0, fid.0),
            vec![
                (ParamMode::Val, "self".into(), list_ty),
                (ParamMode::Val, "f".into(), f_ty),
            ],
            vec![
                list_typed_var(out_v, "__out", list_ty, false, true, false),
                list_typed_var(n_v, "__n", Type::I27, false, false, false),
                list_typed_var(i_v, "__i", Type::I27, false, true, false),
            ],
            vec![out_v],
            list_ty,
            list_ty,
            stmts,
        );
        self.checker.list_hof_cache.insert(key, sig.clone());
        sig
    }

    pub(super) fn build_or_get_any_all(
        &mut self,
        lid: ListId,
        list_ty: Type,
        elem_ty: Type,
        fid: FuncTypeId,
        is_any: bool,
    ) -> FuncSig {
        let mname = if is_any { "any" } else { "all" };
        let key = (lid, mname, None, Some(fid));
        if let Some(sig) = self.checker.list_hof_cache.get(&key) {
            return sig.clone();
        }
        let span = Span::default();
        let elem_w = self.checker.types.lists[lid.0].elem_width_trits;
        let f_ty = Type::Func(fid, true);
        let (self_v, f_v, n_v, i_v) = (VarId(0), VarId(1), VarId(2), VarId(3));
        let self_e = list_var_e(self_v, list_ty, span);
        let f_e = list_var_e(f_v, f_ty, span);
        let n_e = list_var_e(n_v, Type::I27, span);
        let i_e = list_var_e(i_v, Type::I27, span);
        let pred = TypedExpr {
            kind: TypedExprKind::ClosureCall {
                callee: Box::new(f_e),
                func_ty: fid,
                args: vec![list_index_expr(
                    self_e.clone(),
                    i_e.clone(),
                    elem_ty,
                    elem_w,
                    span,
                )],
            },
            ty: Type::Bool,
            span,
        };
        let cond = if is_any {
            pred
        } else {
            TypedExpr {
                kind: TypedExprKind::Unary {
                    op: UnaryOp::NotBool,
                    expr: Box::new(pred),
                },
                ty: Type::Bool,
                span,
            }
        };
        let early_ret = TypedExpr {
            kind: TypedExprKind::BoolConst(is_any),
            ty: Type::Bool,
            span,
        };
        let end_ret = TypedExpr {
            kind: TypedExprKind::BoolConst(!is_any),
            ty: Type::Bool,
            span,
        };
        let stmts = vec![
            TypedStmt::Assign {
                target: list_var_p(n_v, Type::I27),
                value: TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Len,
                        list_id: lid,
                        args: vec![self_e],
                    },
                    ty: Type::I27,
                    span,
                },
            },
            TypedStmt::Assign {
                target: list_var_p(i_v, Type::I27),
                value: int_c(0, span),
            },
            TypedStmt::While {
                cond: bin_e(BinaryOp::Lt, i_e, n_e, Type::Bool, span),
                body: TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: vec![
                        TypedStmt::If {
                            cond,
                            then_block: TypedBlock {
                                owned_locals: Vec::new(),
                                stmts: vec![TypedStmt::Return {
                                    value: Some(early_ret),
                                }],
                            },
                            else_block: None,
                        },
                        inc_stmt(i_v, span),
                    ],
                },
            },
            TypedStmt::Return {
                value: Some(end_ret),
            },
        ];
        let sig = self.alloc_list_helper_fn(
            format!("__list_{mname}_{}_{}", lid.0, fid.0),
            vec![
                (ParamMode::Val, "self".into(), list_ty),
                (ParamMode::Val, "f".into(), f_ty),
            ],
            vec![
                list_typed_var(n_v, "__n", Type::I27, false, false, false),
                list_typed_var(i_v, "__i", Type::I27, false, true, false),
            ],
            Vec::new(),
            Type::Bool,
            list_ty,
            stmts,
        );
        self.checker.list_hof_cache.insert(key, sig.clone());
        sig
    }
}
