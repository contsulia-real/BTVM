use super::*;

impl<'ast> Checker<'ast> {
    pub(super) fn ensure_builtin_clone_impl(
        &mut self,
        ty: Type,
        mid: ModuleId,
        scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<(), CompileError> {
        if self.impls.resolved.contains_key(&(ty, CLONE)) {
            return Ok(());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "builtin Clone resolution depth limit exceeded",
            ));
        }

        let iface_mod = self.iface_decls[CLONE.0].0;
        let (owner_mod, is_pub) = if ty == Type::String
            || (!self.types.is_move(ty)
                && ty != Type::Unit
                && !self.types.contains_iface_view(ty)
                && !matches!(ty, Type::Func(_, true)))
        {
            (iface_mod, true)
        } else if let Type::List(lid) = ty {
            let elem = self.types.lists[lid.0].elem;
            if !self.types.is_move(elem) {
                (iface_mod, true)
            } else {
                self.ensure_impls(elem, scopes, depth + 1, span)?;
                self.ensure_builtin_clone_impl(elem, mid, scopes, depth + 1, span)?;
                let Some(&(owner, e_pub, _)) = self.impls.resolved.get(&(elem, CLONE)) else {
                    return Ok(());
                };
                if !e_pub && owner != mid {
                    return Ok(());
                }
                (if e_pub { iface_mod } else { mid }, e_pub)
            }
        } else if let Type::Struct(sid) = ty
            && self.types.structs[sid.0].is_tuple
        {
            let field_tys: Vec<Type> = self.types.structs[sid.0]
                .fields
                .iter()
                .map(|f| f.ty)
                .collect();
            let mut all_pub = true;
            for fty in field_tys {
                self.ensure_impls(fty, scopes, depth + 1, span)?;
                self.ensure_builtin_clone_impl(fty, mid, scopes, depth + 1, span)?;
                let Some(&(owner, f_pub, _)) = self.impls.resolved.get(&(fty, CLONE)) else {
                    return Ok(());
                };
                if !f_pub && owner != mid {
                    return Ok(());
                }
                all_pub &= f_pub;
            }
            (if all_pub { iface_mod } else { mid }, all_pub)
        } else {
            return Ok(());
        };

        let sig = self.build_builtin_clone(ty, owner_mod);
        self.impls.builtin_ops.insert((ty, CLONE));
        self.impls
            .resolved
            .insert((ty, CLONE), (owner_mod, is_pub, vec![sig]));
        Ok(())
    }

    fn build_builtin_clone(&mut self, ty: Type, mid: ModuleId) -> FuncSig {
        let span = Span::default();
        let tname = sanitize_symbol(&self.types.type_name(ty));
        let params = vec![(ParamMode::Val, "self".into(), ty)];
        let self_var = TypedExpr {
            kind: TypedExprKind::Var {
                id: VarId(0),
                is_global: false,
            },
            ty,
            span,
        };

        if ty == Type::String {
            let expr = TypedExpr {
                kind: TypedExprKind::StringOp {
                    op: StringOp::Clone,
                    args: vec![self_var],
                },
                ty: Type::String,
                span,
            };
            return self.alloc_builtin_fn(
                "__builtin_string_clone".into(),
                params,
                Type::String,
                ty,
                mid,
                TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: vec![TypedStmt::Return { value: Some(expr) }],
                },
            );
        }

        if let Type::List(lid) = ty {
            let elem = self.types.lists[lid.0].elem;
            if !self.types.is_move(elem) {
                let expr = TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Clone,
                        list_id: lid,
                        args: vec![self_var],
                    },
                    ty,
                    span,
                };
                return self.alloc_builtin_fn(
                    format!("__builtin_{tname}_clone"),
                    params,
                    ty,
                    ty,
                    mid,
                    TypedBlock {
                        owned_locals: Vec::new(),
                        stmts: vec![TypedStmt::Return { value: Some(expr) }],
                    },
                );
            }
            return self.build_move_list_clone_fn(ty, lid, elem, mid);
        }

        if let Type::Struct(sid) = ty {
            let fields: Vec<(usize, u32, Type)> = self.types.structs[sid.0]
                .fields
                .iter()
                .enumerate()
                .map(|(i, f)| (i, f.offset_trits, f.ty))
                .collect();
            let mut lit_fields = Vec::with_capacity(fields.len());
            for (fidx, off, fty) in fields {
                let f_clone_id = self.impls.resolved[&(fty, CLONE)].2[0].id;
                let field_val = TypedExpr {
                    kind: TypedExprKind::FieldAccess {
                        base: Box::new(self_var.clone()),
                        field_idx: fidx,
                        offset_trits: off,
                    },
                    ty: fty,
                    span,
                };
                let cloned = TypedExpr {
                    kind: TypedExprKind::Call {
                        func: f_clone_id,
                        args: vec![field_val],
                    },
                    ty: fty,
                    span,
                };
                lit_fields.push((off, cloned));
            }
            let expr = TypedExpr {
                kind: TypedExprKind::StructLit {
                    struct_id: sid,
                    fields: lit_fields,
                },
                ty,
                span,
            };
            return self.alloc_builtin_fn(
                format!("__builtin_{tname}_clone"),
                params,
                ty,
                ty,
                mid,
                TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: vec![TypedStmt::Return { value: Some(expr) }],
                },
            );
        }

        self.alloc_builtin_fn(
            format!("__builtin_{tname}_clone"),
            params,
            ty,
            ty,
            mid,
            TypedBlock {
                owned_locals: Vec::new(),
                stmts: vec![TypedStmt::Return {
                    value: Some(self_var),
                }],
            },
        )
    }

    fn build_move_list_clone_fn(
        &mut self,
        list_ty: Type,
        lid: ListId,
        elem: Type,
        mid: ModuleId,
    ) -> FuncSig {
        let span = Span::default();
        let tname = sanitize_symbol(&self.types.type_name(list_ty));
        let elem_w = self.types.lists[lid.0].elem_width_trits;
        let elem_clone_id = self.impls.resolved[&(elem, CLONE)].2[0].id;
        let id = FuncId(self.funcs.len());

        let self_vid = VarId(0);
        let out_vid = VarId(1);
        let n_vid = VarId(2);
        let i_vid = VarId(3);
        let locals = vec![
            TypedVar {
                id: self_vid,
                name: "self".into(),
                ty: list_ty,
                is_param: true,
                is_var: false,
                is_move_param: false,
                is_borrowed_ptr: false,
            },
            TypedVar {
                id: out_vid,
                name: "__out".into(),
                ty: list_ty,
                is_param: false,
                is_var: true,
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

        let self_expr = TypedExpr {
            kind: TypedExprKind::Var {
                id: self_vid,
                is_global: false,
            },
            ty: list_ty,
            span,
        };
        let out_expr = TypedExpr {
            kind: TypedExprKind::Var {
                id: out_vid,
                is_global: false,
            },
            ty: list_ty,
            span,
        };
        let n_expr = TypedExpr {
            kind: TypedExprKind::Var {
                id: n_vid,
                is_global: false,
            },
            ty: Type::I27,
            span,
        };
        let i_expr = TypedExpr {
            kind: TypedExprKind::Var {
                id: i_vid,
                is_global: false,
            },
            ty: Type::I27,
            span,
        };
        let var_place = |vid: VarId, ty: Type| TypedPlace {
            root: TypedPlaceRoot::Var {
                id: vid,
                is_global: false,
            },
            steps: Vec::new(),
            ty,
        };

        let elem_read = TypedExpr {
            kind: TypedExprKind::ListIndex {
                target: Box::new(self_expr.clone()),
                index: Box::new(i_expr.clone()),
                elem_width_trits: elem_w,
            },
            ty: elem,
            span,
        };
        let cloned_elem = TypedExpr {
            kind: TypedExprKind::Call {
                func: elem_clone_id,
                args: vec![elem_read],
            },
            ty: elem,
            span,
        };

        let stmts = vec![
            TypedStmt::Assign {
                target: var_place(out_vid, list_ty),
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
                target: var_place(n_vid, Type::I27),
                value: TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Len,
                        list_id: lid,
                        args: vec![self_expr],
                    },
                    ty: Type::I27,
                    span,
                },
            },
            TypedStmt::Expr(TypedExpr {
                kind: TypedExprKind::ListOp {
                    op: ListOp::Reserve,
                    list_id: lid,
                    args: vec![out_expr.clone(), n_expr.clone()],
                },
                ty: Type::Unit,
                span,
            }),
            TypedStmt::Assign {
                target: var_place(i_vid, Type::I27),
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
                        lhs: Box::new(i_expr.clone()),
                        rhs: Box::new(n_expr),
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
                                args: vec![out_expr, cloned_elem],
                            },
                            ty: Type::Unit,
                            span,
                        }),
                        TypedStmt::CompoundAssign {
                            target: var_place(i_vid, Type::I27),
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
            TypedStmt::Return {
                value: Some(TypedExpr {
                    kind: TypedExprKind::Move { id: out_vid },
                    ty: list_ty,
                    span,
                }),
            },
        ];

        let symbol = format!("__builtin_{tname}_clone");
        let sig = FuncSig {
            id,
            owner_mod: mid.0,
            is_pub: true,
            symbol: symbol.clone(),
            is_variadic: false,
            params: vec![(ParamMode::Val, "self".into(), list_ty)],
            return_type: list_ty,
        };
        self.funcs.push(Some(TypedFunc {
            id,
            symbol,
            params: vec![self_vid],
            return_type: list_ty,
            locals,
            body: TypedBlock {
                owned_locals: vec![out_vid],
                stmts,
            },
            extern_link: None,
            mod_id: None,
            span,
            source_file: None,
            closure_captures: Vec::new(),
        }));
        self.method_targets.insert(id, list_ty);
        sig
    }
}
