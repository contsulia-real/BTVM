use super::*;

pub(super) enum EitherCmp {
    Direct(FuncId),
    Closure(FuncTypeId),
}

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(super) fn build_or_get_fold(
        &mut self,
        lid: ListId,
        list_ty: Type,
        elem_ty: Type,
        u_ty: Type,
        fid: FuncTypeId,
    ) -> FuncSig {
        let key = (lid, "fold", Some(u_ty), Some(fid));
        if let Some(sig) = self.checker.list_hof_cache.get(&key) {
            return sig.clone();
        }
        let span = Span::default();
        let elem_w = self.checker.types.lists[lid.0].elem_width_trits;
        let f_ty = Type::Func(fid, true);
        let u_is_move = self.checker.types.is_move(u_ty);
        let u_needs_drop = self.checker.types.needs_drop(u_ty);
        let (self_v, init_v, f_v, acc_v, n_v, i_v) =
            (VarId(0), VarId(1), VarId(2), VarId(3), VarId(4), VarId(5));
        let self_e = list_var_e(self_v, list_ty, span);
        let f_e = list_var_e(f_v, f_ty, span);
        let acc_e = list_var_e(acc_v, u_ty, span);
        let n_e = list_var_e(n_v, Type::I27, span);
        let i_e = list_var_e(i_v, Type::I27, span);
        let init_val = if u_is_move {
            TypedExpr {
                kind: TypedExprKind::Move { id: init_v },
                ty: u_ty,
                span,
            }
        } else {
            list_var_e(init_v, u_ty, span)
        };
        let ret_val = if u_is_move {
            TypedExpr {
                kind: TypedExprKind::Move { id: acc_v },
                ty: u_ty,
                span,
            }
        } else {
            acc_e.clone()
        };
        let step_call = TypedExpr {
            kind: TypedExprKind::ClosureCall {
                callee: Box::new(f_e),
                func_ty: fid,
                args: vec![
                    acc_e,
                    list_index_expr(self_e.clone(), i_e.clone(), elem_ty, elem_w, span),
                ],
            },
            ty: u_ty,
            span,
        };
        let stmts = vec![
            TypedStmt::Assign {
                target: list_var_p(acc_v, u_ty),
                value: init_val,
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
                        TypedStmt::Assign {
                            target: list_var_p(acc_v, u_ty),
                            value: step_call,
                        },
                        inc_stmt(i_v, span),
                    ],
                },
            },
            TypedStmt::Return {
                value: Some(ret_val),
            },
        ];
        let owned = if u_needs_drop {
            vec![acc_v]
        } else {
            Vec::new()
        };
        let sig = self.alloc_list_helper_fn(
            format!("__list_fold_{}_{}", lid.0, fid.0),
            vec![
                (ParamMode::Val, "self".into(), list_ty),
                (ParamMode::Move, "init".into(), u_ty),
                (ParamMode::Val, "f".into(), f_ty),
            ],
            vec![
                list_typed_var(acc_v, "__acc", u_ty, false, true, false),
                list_typed_var(n_v, "__n", Type::I27, false, false, false),
                list_typed_var(i_v, "__i", Type::I27, false, true, false),
            ],
            owned,
            u_ty,
            list_ty,
            stmts,
        );
        self.checker.list_hof_cache.insert(key, sig.clone());
        sig
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_or_get_find(
        &mut self,
        lid: ListId,
        list_ty: Type,
        elem_ty: Type,
        opt_eid: EnumId,
        opt_ty: Type,
        fid: FuncTypeId,
        elem_clone_fn: Option<FuncId>,
    ) -> FuncSig {
        let key = (lid, "find", None, Some(fid));
        if let Some(sig) = self.checker.list_hof_cache.get(&key) {
            return sig.clone();
        }
        let span = Span::default();
        let elem_w = self.checker.types.lists[lid.0].elem_width_trits;
        let some_off = self.checker.types.enums[opt_eid.0].variants[0].fields[0].offset_trits;
        let f_ty = Type::Func(fid, true);
        let (self_v, f_v, n_v, i_v) = (VarId(0), VarId(1), VarId(2), VarId(3));
        let self_e = list_var_e(self_v, list_ty, span);
        let f_e = list_var_e(f_v, f_ty, span);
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
        let found_val = if let Some(cf) = elem_clone_fn {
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
        let some_expr = TypedExpr {
            kind: TypedExprKind::EnumConstruct {
                enum_id: opt_eid,
                variant_idx: 0,
                args: vec![(some_off, found_val)],
            },
            ty: opt_ty,
            span,
        };
        let none_expr = TypedExpr {
            kind: TypedExprKind::EnumConstruct {
                enum_id: opt_eid,
                variant_idx: 1,
                args: Vec::new(),
            },
            ty: opt_ty,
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
                            cond: pred,
                            then_block: TypedBlock {
                                owned_locals: Vec::new(),
                                stmts: vec![TypedStmt::Return {
                                    value: Some(some_expr),
                                }],
                            },
                            else_block: None,
                        },
                        inc_stmt(i_v, span),
                    ],
                },
            },
            TypedStmt::Return {
                value: Some(none_expr),
            },
        ];
        let sig = self.alloc_list_helper_fn(
            format!("__list_find_{}_{}", lid.0, fid.0),
            vec![
                (ParamMode::Val, "self".into(), list_ty),
                (ParamMode::Val, "f".into(), f_ty),
            ],
            vec![
                list_typed_var(n_v, "__n", Type::I27, false, false, false),
                list_typed_var(i_v, "__i", Type::I27, false, true, false),
            ],
            Vec::new(),
            opt_ty,
            list_ty,
            stmts,
        );
        self.checker.list_hof_cache.insert(key, sig.clone());
        sig
    }

    pub(super) fn build_or_get_sort(
        &mut self,
        lid: ListId,
        list_ty: Type,
        elem_ty: Type,
        cmp_kind: EitherCmp,
    ) -> FuncSig {
        let (mname, fid_opt) = match cmp_kind {
            EitherCmp::Direct(_) => ("sort", None),
            EitherCmp::Closure(fid) => ("sort_by", Some(fid)),
        };
        let key = (lid, mname, None, fid_opt);
        if let Some(sig) = self.checker.list_hof_cache.get(&key) {
            return sig.clone();
        }
        let span = Span::default();
        let elem_w = self.checker.types.lists[lid.0].elem_width_trits;
        let has_cmp_param = matches!(cmp_kind, EitherCmp::Closure(_));
        let base_idx = if has_cmp_param { 2 } else { 1 };
        let (self_v, cmp_v) = (VarId(0), VarId(1));
        let (n_v, start_v, end_v, root_v, left_v, right_v, best_v) = (
            VarId(base_idx),
            VarId(base_idx + 1),
            VarId(base_idx + 2),
            VarId(base_idx + 3),
            VarId(base_idx + 4),
            VarId(base_idx + 5),
            VarId(base_idx + 6),
        );
        let self_e = list_var_e(self_v, list_ty, span);
        let n_e = list_var_e(n_v, Type::I27, span);
        let start_e = list_var_e(start_v, Type::I27, span);
        let end_e = list_var_e(end_v, Type::I27, span);
        let root_e = list_var_e(root_v, Type::I27, span);
        let left_e = list_var_e(left_v, Type::I27, span);
        let right_e = list_var_e(right_v, Type::I27, span);
        let best_e = list_var_e(best_v, Type::I27, span);

        let cmp_call = |a_idx: TypedExpr, b_idx: TypedExpr| -> TypedExpr {
            let a_e = list_index_expr(self_e.clone(), a_idx, elem_ty, elem_w, span);
            let b_e = list_index_expr(self_e.clone(), b_idx, elem_ty, elem_w, span);
            match cmp_kind {
                EitherCmp::Direct(func) => TypedExpr {
                    kind: TypedExprKind::Call {
                        func,
                        args: vec![a_e, b_e],
                    },
                    ty: Type::Trit,
                    span,
                },
                EitherCmp::Closure(fid) => TypedExpr {
                    kind: TypedExprKind::ClosureCall {
                        callee: Box::new(list_var_e(cmp_v, Type::Func(fid, true), span)),
                        func_ty: fid,
                        args: vec![a_e, b_e],
                    },
                    ty: Type::Trit,
                    span,
                },
            }
        };
        let minus_one_trit = TypedExpr {
            kind: TypedExprKind::TritConst(-1),
            ty: Type::Trit,
            span,
        };
        let build_sift_down = |init_root: TypedExpr, heap_len: TypedExpr| -> Vec<TypedStmt> {
            vec![
                TypedStmt::Assign {
                    target: list_var_p(root_v, Type::I27),
                    value: init_root,
                },
                TypedStmt::Loop {
                    body: TypedBlock {
                        owned_locals: Vec::new(),
                        stmts: vec![
                            TypedStmt::Assign {
                                target: list_var_p(left_v, Type::I27),
                                value: bin_e(
                                    BinaryOp::Add,
                                    bin_e(
                                        BinaryOp::Mul,
                                        int_c(2, span),
                                        root_e.clone(),
                                        Type::I27,
                                        span,
                                    ),
                                    int_c(1, span),
                                    Type::I27,
                                    span,
                                ),
                            },
                            TypedStmt::If {
                                cond: bin_e(
                                    BinaryOp::Ge,
                                    left_e.clone(),
                                    heap_len.clone(),
                                    Type::Bool,
                                    span,
                                ),
                                then_block: TypedBlock {
                                    owned_locals: Vec::new(),
                                    stmts: vec![TypedStmt::Break],
                                },
                                else_block: None,
                            },
                            TypedStmt::Assign {
                                target: list_var_p(best_v, Type::I27),
                                value: left_e.clone(),
                            },
                            TypedStmt::Assign {
                                target: list_var_p(right_v, Type::I27),
                                value: bin_e(
                                    BinaryOp::Add,
                                    left_e.clone(),
                                    int_c(1, span),
                                    Type::I27,
                                    span,
                                ),
                            },
                            TypedStmt::If {
                                cond: bin_e(
                                    BinaryOp::BoolAnd,
                                    bin_e(
                                        BinaryOp::Lt,
                                        right_e.clone(),
                                        heap_len,
                                        Type::Bool,
                                        span,
                                    ),
                                    bin_e(
                                        BinaryOp::Eq,
                                        cmp_call(best_e.clone(), right_e.clone()),
                                        minus_one_trit.clone(),
                                        Type::Bool,
                                        span,
                                    ),
                                    Type::Bool,
                                    span,
                                ),
                                then_block: TypedBlock {
                                    owned_locals: Vec::new(),
                                    stmts: vec![TypedStmt::Assign {
                                        target: list_var_p(best_v, Type::I27),
                                        value: right_e.clone(),
                                    }],
                                },
                                else_block: None,
                            },
                            TypedStmt::If {
                                cond: bin_e(
                                    BinaryOp::Ne,
                                    cmp_call(root_e.clone(), best_e.clone()),
                                    minus_one_trit.clone(),
                                    Type::Bool,
                                    span,
                                ),
                                then_block: TypedBlock {
                                    owned_locals: Vec::new(),
                                    stmts: vec![TypedStmt::Break],
                                },
                                else_block: None,
                            },
                            TypedStmt::Expr(TypedExpr {
                                kind: TypedExprKind::ListOp {
                                    op: ListOp::Swap,
                                    list_id: lid,
                                    args: vec![self_e.clone(), root_e.clone(), best_e.clone()],
                                },
                                ty: Type::Unit,
                                span,
                            }),
                            TypedStmt::Assign {
                                target: list_var_p(root_v, Type::I27),
                                value: best_e.clone(),
                            },
                        ],
                    },
                },
            ]
        };

        let mut heapify_body = build_sift_down(start_e.clone(), n_e.clone());
        heapify_body.push(TypedStmt::CompoundAssign {
            target: list_var_p(start_v, Type::I27),
            op: BinaryOp::Sub,
            value: int_c(1, span),
        });

        let mut sort_body = vec![TypedStmt::Expr(TypedExpr {
            kind: TypedExprKind::ListOp {
                op: ListOp::Swap,
                list_id: lid,
                args: vec![self_e.clone(), int_c(0, span), end_e.clone()],
            },
            ty: Type::Unit,
            span,
        })];
        sort_body.extend(build_sift_down(int_c(0, span), end_e.clone()));
        sort_body.push(TypedStmt::CompoundAssign {
            target: list_var_p(end_v, Type::I27),
            op: BinaryOp::Sub,
            value: int_c(1, span),
        });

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
            TypedStmt::If {
                cond: bin_e(BinaryOp::Le, n_e.clone(), int_c(1, span), Type::Bool, span),
                then_block: TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: vec![TypedStmt::Return { value: None }],
                },
                else_block: None,
            },
            TypedStmt::Assign {
                target: list_var_p(start_v, Type::I27),
                value: bin_e(
                    BinaryOp::Sub,
                    bin_e(BinaryOp::Div, n_e.clone(), int_c(2, span), Type::I27, span),
                    int_c(1, span),
                    Type::I27,
                    span,
                ),
            },
            TypedStmt::While {
                cond: bin_e(BinaryOp::Ge, start_e, int_c(0, span), Type::Bool, span),
                body: TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: heapify_body,
                },
            },
            TypedStmt::Assign {
                target: list_var_p(end_v, Type::I27),
                value: bin_e(BinaryOp::Sub, n_e, int_c(1, span), Type::I27, span),
            },
            TypedStmt::While {
                cond: bin_e(BinaryOp::Gt, end_e, int_c(0, span), Type::Bool, span),
                body: TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: sort_body,
                },
            },
            TypedStmt::Return { value: None },
        ];

        let mut params = vec![(ParamMode::Var, "self".into(), list_ty)];
        let sym = if let EitherCmp::Closure(fid) = cmp_kind {
            params.push((ParamMode::Val, "cmp".into(), Type::Func(fid, true)));
            format!("__list_sort_by_{}_{}", lid.0, fid.0)
        } else {
            format!("__list_sort_{}", lid.0)
        };
        let extra = vec![
            list_typed_var(n_v, "__n", Type::I27, false, false, false),
            list_typed_var(start_v, "__start", Type::I27, false, true, false),
            list_typed_var(end_v, "__end", Type::I27, false, true, false),
            list_typed_var(root_v, "__root", Type::I27, false, true, false),
            list_typed_var(left_v, "__left", Type::I27, false, false, false),
            list_typed_var(right_v, "__right", Type::I27, false, false, false),
            list_typed_var(best_v, "__best", Type::I27, false, true, false),
        ];
        let sig =
            self.alloc_list_helper_fn(sym, params, extra, Vec::new(), Type::Unit, list_ty, stmts);
        self.checker.list_hof_cache.insert(key, sig.clone());
        sig
    }
}
