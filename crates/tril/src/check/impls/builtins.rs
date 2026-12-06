use super::*;

impl<'ast> Checker<'ast> {
    pub(super) fn alloc_builtin_fn(
        &mut self,
        symbol: String,
        params: Vec<(ParamMode, String, Type)>,
        return_type: Type,
        ty: Type,
        mid: ModuleId,
        body: TypedBlock,
    ) -> FuncSig {
        let span = Span::default();
        let id = FuncId(self.funcs.len());
        let mut typed_params = Vec::with_capacity(params.len());
        let mut locals = Vec::with_capacity(params.len());
        for (idx, (mode, name, pty)) in params.iter().enumerate() {
            let vid = VarId(idx);
            typed_params.push(vid);
            locals.push(TypedVar {
                id: vid,
                name: name.clone(),
                ty: *pty,
                is_param: true,
                is_var: *mode == ParamMode::Var,
                is_move_param: *mode == ParamMode::Move,
                is_borrowed_ptr: false,
            });
        }
        let sig = FuncSig {
            id,
            owner_mod: mid.0,
            is_pub: true,
            symbol: symbol.clone(),
            is_variadic: false,
            params,
            return_type,
        };
        self.funcs.push(Some(TypedFunc {
            id,
            symbol,
            params: typed_params,
            return_type,
            locals,
            body,
            extern_link: None,
            mod_id: None,
            span,
            source_file: None,
            closure_captures: Vec::new(),
        }));
        self.method_targets.insert(id, ty);
        sig
    }

    pub(in crate::check) fn lookup_operator_impl(
        &mut self,
        ty: Type,
        iface: IfaceId,
        mid: ModuleId,
        scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<Option<Vec<FuncSig>>, CompileError> {
        self.ensure_impls(ty, scopes, depth, span)?;
        if matches!(iface, EQ | ORD | HASH | CLONE) {
            self.ensure_builtin_iface_impl(ty, iface, mid, scopes, depth, span)?;
        }
        Ok(self
            .impls
            .resolved
            .get(&(ty, iface))
            .and_then(|(owner, public, sigs)| (*public || *owner == mid).then(|| sigs.clone())))
    }

    pub(super) fn ensure_builtin_iface_impl(
        &mut self,
        ty: Type,
        iface: IfaceId,
        mid: ModuleId,
        scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<(), CompileError> {
        if iface == DISPLAY {
            self.ensure_display_method(ty);
            return Ok(());
        }
        if iface == CLONE {
            return self.ensure_builtin_clone_impl(ty, mid, scopes, depth, span);
        }
        if matches!(iface, ADD | SUB | MUL | DIV | MOD | NEG) {
            if self.impls.resolved.contains_key(&(ty, iface)) || !ty.is_numeric() {
                return Ok(());
            }
            if iface == MOD && ty.is_float() {
                return Ok(());
            }
            let sig = self.build_builtin_arith_op(ty, iface, self.iface_decls[iface.0].0);
            self.impls.builtin_ops.insert((ty, iface));
            self.impls
                .resolved
                .insert((ty, iface), (self.iface_decls[iface.0].0, true, vec![sig]));
            return Ok(());
        }
        if !matches!(iface, EQ | ORD | HASH) || self.impls.resolved.contains_key(&(ty, iface)) {
            return Ok(());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "builtin interface resolution depth limit exceeded",
            ));
        }

        let iface_mod = self.iface_decls[iface.0].0;
        let (owner_mod, is_pub) = match ty {
            Type::Trit
            | Type::Bool
            | Type::I3
            | Type::I9
            | Type::I27
            | Type::F27
            | Type::F54
            | Type::String => (iface_mod, true),
            Type::Enum(eid) if matches!(iface, EQ | HASH) && self.types.is_unit_only_enum(eid) => {
                (iface_mod, true)
            }
            Type::Struct(sid) if self.types.structs[sid.0].is_tuple => {
                let field_tys: Vec<Type> = self.types.structs[sid.0]
                    .fields
                    .iter()
                    .map(|f| f.ty)
                    .collect();
                let mut all_pub = true;
                for fty in field_tys {
                    self.ensure_impls(fty, scopes, depth + 1, span)?;
                    if !self.impls.resolved.contains_key(&(fty, iface)) {
                        self.ensure_builtin_iface_impl(fty, iface, mid, scopes, depth + 1, span)?;
                    }
                    let Some(&(owner, f_pub, _)) = self.impls.resolved.get(&(fty, iface)) else {
                        return Ok(());
                    };
                    if !f_pub && owner != mid {
                        return Ok(());
                    }
                    all_pub &= f_pub;
                }
                (if all_pub { iface_mod } else { mid }, all_pub)
            }
            _ => return Ok(()),
        };

        let sigs = match iface {
            EQ => self.build_builtin_eq(ty, owner_mod),
            ORD => {
                self.ensure_builtin_iface_impl(ty, EQ, mid, scopes, depth + 1, span)?;
                self.build_builtin_ord(ty, owner_mod)
            }
            HASH => self.build_builtin_hash(ty, owner_mod),
            _ => unreachable!(),
        };
        self.impls.builtin_ops.insert((ty, iface));
        self.impls
            .resolved
            .insert((ty, iface), (owner_mod, is_pub, sigs));
        Ok(())
    }

    fn build_builtin_eq(&mut self, ty: Type, mid: ModuleId) -> Vec<FuncSig> {
        let span = Span::default();
        let tname = sanitize_symbol(&self.types.type_name(ty));
        let params = vec![
            (ParamMode::Val, "self".into(), ty),
            (ParamMode::Val, "other".into(), ty),
        ];
        let self_var = TypedExpr {
            kind: TypedExprKind::Var {
                id: VarId(0),
                is_global: false,
            },
            ty,
            span,
        };
        let other_var = TypedExpr {
            kind: TypedExprKind::Var {
                id: VarId(1),
                is_global: false,
            },
            ty,
            span,
        };
        let eq_expr = if ty == Type::String {
            TypedExpr {
                kind: TypedExprKind::StringOp {
                    op: StringOp::Eq,
                    args: vec![self_var.clone(), other_var.clone()],
                },
                ty: Type::Bool,
                span,
            }
        } else if let Type::Struct(sid) = ty {
            let fields: Vec<(usize, u32, Type)> = self.types.structs[sid.0]
                .fields
                .iter()
                .enumerate()
                .map(|(i, f)| (i, f.offset_trits, f.ty))
                .collect();
            let mut acc: Option<TypedExpr> = None;
            for (fidx, off, fty) in fields {
                let f_eq_id = self.impls.resolved[&(fty, EQ)].2[0].id;
                let lhs_f = TypedExpr {
                    kind: TypedExprKind::FieldAccess {
                        base: Box::new(self_var.clone()),
                        field_idx: fidx,
                        offset_trits: off,
                    },
                    ty: fty,
                    span,
                };
                let rhs_f = TypedExpr {
                    kind: TypedExprKind::FieldAccess {
                        base: Box::new(other_var.clone()),
                        field_idx: fidx,
                        offset_trits: off,
                    },
                    ty: fty,
                    span,
                };
                let cmp_f = TypedExpr {
                    kind: TypedExprKind::Call {
                        func: f_eq_id,
                        args: vec![lhs_f, rhs_f],
                    },
                    ty: Type::Bool,
                    span,
                };
                acc = Some(match acc {
                    None => cmp_f,
                    Some(prev) => TypedExpr {
                        kind: TypedExprKind::Binary {
                            op: BinaryOp::BoolAnd,
                            lhs: Box::new(prev),
                            rhs: Box::new(cmp_f),
                        },
                        ty: Type::Bool,
                        span,
                    },
                });
            }
            acc.unwrap_or(TypedExpr {
                kind: TypedExprKind::BoolConst(true),
                ty: Type::Bool,
                span,
            })
        } else {
            TypedExpr {
                kind: TypedExprKind::Binary {
                    op: BinaryOp::Eq,
                    lhs: Box::new(self_var.clone()),
                    rhs: Box::new(other_var.clone()),
                },
                ty: Type::Bool,
                span,
            }
        };
        let eq_sig = self.alloc_builtin_fn(
            format!("__builtin_{tname}_eq"),
            params.clone(),
            Type::Bool,
            ty,
            mid,
            TypedBlock {
                owned_locals: Vec::new(),
                stmts: vec![TypedStmt::Return {
                    value: Some(eq_expr),
                }],
            },
        );
        let ne_expr = if ty == Type::String {
            TypedExpr {
                kind: TypedExprKind::StringOp {
                    op: StringOp::Ne,
                    args: vec![self_var, other_var],
                },
                ty: Type::Bool,
                span,
            }
        } else if matches!(ty, Type::Struct(_)) {
            TypedExpr {
                kind: TypedExprKind::Unary {
                    op: UnaryOp::NotBool,
                    expr: Box::new(TypedExpr {
                        kind: TypedExprKind::Call {
                            func: eq_sig.id,
                            args: vec![self_var, other_var],
                        },
                        ty: Type::Bool,
                        span,
                    }),
                },
                ty: Type::Bool,
                span,
            }
        } else {
            TypedExpr {
                kind: TypedExprKind::Binary {
                    op: BinaryOp::Ne,
                    lhs: Box::new(self_var),
                    rhs: Box::new(other_var),
                },
                ty: Type::Bool,
                span,
            }
        };
        let ne_sig = self.alloc_builtin_fn(
            format!("__builtin_{tname}_ne"),
            params,
            Type::Bool,
            ty,
            mid,
            TypedBlock {
                owned_locals: Vec::new(),
                stmts: vec![TypedStmt::Return {
                    value: Some(ne_expr),
                }],
            },
        );
        vec![eq_sig, ne_sig]
    }

    fn build_builtin_ord(&mut self, ty: Type, mid: ModuleId) -> Vec<FuncSig> {
        let span = Span::default();
        let tname = sanitize_symbol(&self.types.type_name(ty));
        let params = vec![
            (ParamMode::Val, "self".into(), ty),
            (ParamMode::Val, "other".into(), ty),
        ];
        let self_var = TypedExpr {
            kind: TypedExprKind::Var {
                id: VarId(0),
                is_global: false,
            },
            ty,
            span,
        };
        let other_var = TypedExpr {
            kind: TypedExprKind::Var {
                id: VarId(1),
                is_global: false,
            },
            ty,
            span,
        };

        let cmp_sig = if let Type::Struct(sid) = ty {
            let fields: Vec<(usize, u32, Type)> = self.types.structs[sid.0]
                .fields
                .iter()
                .enumerate()
                .map(|(i, f)| (i, f.offset_trits, f.ty))
                .collect();
            let id = FuncId(self.funcs.len());
            let mut locals = vec![
                TypedVar {
                    id: VarId(0),
                    name: "self".into(),
                    ty,
                    is_param: true,
                    is_var: false,
                    is_move_param: false,
                    is_borrowed_ptr: false,
                },
                TypedVar {
                    id: VarId(1),
                    name: "other".into(),
                    ty,
                    is_param: true,
                    is_var: false,
                    is_move_param: false,
                    is_borrowed_ptr: false,
                },
            ];
            let mut stmts = Vec::new();
            let zero_trit = TypedExpr {
                kind: TypedExprKind::TritConst(0),
                ty: Type::Trit,
                span,
            };
            for (idx, (fidx, off, fty)) in fields.iter().enumerate() {
                let f_cmp_id = self.impls.resolved[&(*fty, ORD)].2[0].id;
                let c_vid = VarId(2 + idx);
                locals.push(TypedVar {
                    id: c_vid,
                    name: format!("__cmp_{idx}"),
                    ty: Type::Trit,
                    is_param: false,
                    is_var: false,
                    is_move_param: false,
                    is_borrowed_ptr: false,
                });
                let lhs_f = TypedExpr {
                    kind: TypedExprKind::FieldAccess {
                        base: Box::new(self_var.clone()),
                        field_idx: *fidx,
                        offset_trits: *off,
                    },
                    ty: *fty,
                    span,
                };
                let rhs_f = TypedExpr {
                    kind: TypedExprKind::FieldAccess {
                        base: Box::new(other_var.clone()),
                        field_idx: *fidx,
                        offset_trits: *off,
                    },
                    ty: *fty,
                    span,
                };
                stmts.push(TypedStmt::Assign {
                    target: TypedPlace {
                        root: TypedPlaceRoot::Var {
                            id: c_vid,
                            is_global: false,
                        },
                        steps: Vec::new(),
                        ty: Type::Trit,
                    },
                    value: TypedExpr {
                        kind: TypedExprKind::Call {
                            func: f_cmp_id,
                            args: vec![lhs_f, rhs_f],
                        },
                        ty: Type::Trit,
                        span,
                    },
                });
                let c_var = TypedExpr {
                    kind: TypedExprKind::Var {
                        id: c_vid,
                        is_global: false,
                    },
                    ty: Type::Trit,
                    span,
                };
                stmts.push(TypedStmt::If {
                    cond: TypedExpr {
                        kind: TypedExprKind::Binary {
                            op: BinaryOp::Ne,
                            lhs: Box::new(c_var.clone()),
                            rhs: Box::new(zero_trit.clone()),
                        },
                        ty: Type::Bool,
                        span,
                    },
                    then_block: TypedBlock {
                        owned_locals: Vec::new(),
                        stmts: vec![TypedStmt::Return { value: Some(c_var) }],
                    },
                    else_block: None,
                });
            }
            stmts.push(TypedStmt::Return {
                value: Some(zero_trit),
            });
            let symbol = format!("__builtin_{tname}_cmp");
            let sig = FuncSig {
                id,
                owner_mod: mid.0,
                is_pub: true,
                symbol: symbol.clone(),
                is_variadic: false,
                params: params.clone(),
                return_type: Type::Trit,
            };
            self.funcs.push(Some(TypedFunc {
                id,
                symbol,
                params: vec![VarId(0), VarId(1)],
                return_type: Type::Trit,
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
            self.method_targets.insert(id, ty);
            sig
        } else {
            let cmp_expr = if ty == Type::String {
                TypedExpr {
                    kind: TypedExprKind::StringOp {
                        op: StringOp::Cmp,
                        args: vec![self_var.clone(), other_var.clone()],
                    },
                    ty: Type::Trit,
                    span,
                }
            } else if ty.is_float() {
                let if_expr =
                    |cond: TypedExpr, then_val: TypedExpr, else_val: TypedExpr| TypedExpr {
                        kind: TypedExprKind::IfExpr {
                            cond: Box::new(cond),
                            then_block: TypedBlock {
                                owned_locals: Vec::new(),
                                stmts: Vec::new(),
                            },
                            then_val: Box::new(then_val),
                            else_block: TypedBlock {
                                owned_locals: Vec::new(),
                                stmts: Vec::new(),
                            },
                            else_val: Box::new(else_val),
                        },
                        ty: Type::Trit,
                        span,
                    };
                let trit_c = |v: i8| TypedExpr {
                    kind: TypedExprKind::TritConst(v),
                    ty: Type::Trit,
                    span,
                };
                let cmp_bin = |op: BinaryOp, lhs: &TypedExpr, rhs: &TypedExpr| TypedExpr {
                    kind: TypedExprKind::Binary {
                        op,
                        lhs: Box::new(lhs.clone()),
                        rhs: Box::new(rhs.clone()),
                    },
                    ty: Type::Bool,
                    span,
                };
                let self_nan = cmp_bin(BinaryOp::Ne, &self_var, &self_var);
                let other_nan = cmp_bin(BinaryOp::Ne, &other_var, &other_var);
                let lt_e = cmp_bin(BinaryOp::Lt, &self_var, &other_var);
                let gt_e = cmp_bin(BinaryOp::Gt, &self_var, &other_var);
                let normal_cmp = if_expr(lt_e, trit_c(-1), if_expr(gt_e, trit_c(1), trit_c(0)));
                let non_nan_self = if_expr(other_nan.clone(), trit_c(-1), normal_cmp);
                let nan_self = if_expr(other_nan, trit_c(0), trit_c(1));
                if_expr(self_nan, nan_self, non_nan_self)
            } else {
                TypedExpr {
                    kind: TypedExprKind::Cmp3 {
                        lhs: Box::new(self_var.clone()),
                        rhs: Box::new(other_var.clone()),
                    },
                    ty: Type::Trit,
                    span,
                }
            };
            self.alloc_builtin_fn(
                format!("__builtin_{tname}_cmp"),
                params.clone(),
                Type::Trit,
                ty,
                mid,
                TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: vec![TypedStmt::Return {
                        value: Some(cmp_expr),
                    }],
                },
            )
        };

        let mut out = vec![cmp_sig.clone()];
        let rel_specs = [
            ("lt", BinaryOp::Lt, BinaryOp::Eq, -1i8),
            ("le", BinaryOp::Le, BinaryOp::Ne, 1i8),
            ("gt", BinaryOp::Gt, BinaryOp::Eq, 1i8),
            ("ge", BinaryOp::Ge, BinaryOp::Ne, -1i8),
        ];
        for (mname, direct_op, trit_op, trit_lit) in rel_specs {
            let expr = if ty.is_numeric() || ty == Type::Bool {
                TypedExpr {
                    kind: TypedExprKind::Binary {
                        op: direct_op,
                        lhs: Box::new(self_var.clone()),
                        rhs: Box::new(other_var.clone()),
                    },
                    ty: Type::Bool,
                    span,
                }
            } else {
                let c = TypedExpr {
                    kind: TypedExprKind::Call {
                        func: cmp_sig.id,
                        args: vec![self_var.clone(), other_var.clone()],
                    },
                    ty: Type::Trit,
                    span,
                };
                TypedExpr {
                    kind: TypedExprKind::Binary {
                        op: trit_op,
                        lhs: Box::new(c),
                        rhs: Box::new(TypedExpr {
                            kind: TypedExprKind::TritConst(trit_lit),
                            ty: Type::Trit,
                            span,
                        }),
                    },
                    ty: Type::Bool,
                    span,
                }
            };
            out.push(self.alloc_builtin_fn(
                format!("__builtin_{tname}_{mname}"),
                params.clone(),
                Type::Bool,
                ty,
                mid,
                TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: vec![TypedStmt::Return { value: Some(expr) }],
                },
            ));
        }
        out
    }

    fn build_builtin_arith_op(&mut self, ty: Type, iface: IfaceId, mid: ModuleId) -> FuncSig {
        let span = Span::default();
        let tname = sanitize_symbol(&self.types.type_name(ty));
        let self_var = TypedExpr {
            kind: TypedExprKind::Var {
                id: VarId(0),
                is_global: false,
            },
            ty,
            span,
        };
        if iface == NEG {
            let expr = TypedExpr {
                kind: TypedExprKind::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(self_var),
                },
                ty,
                span,
            };
            return self.alloc_builtin_fn(
                format!("__builtin_{tname}_neg"),
                vec![(ParamMode::Val, "self".into(), ty)],
                ty,
                ty,
                mid,
                TypedBlock {
                    owned_locals: Vec::new(),
                    stmts: vec![TypedStmt::Return { value: Some(expr) }],
                },
            );
        }
        let (mname, bin_op) = match iface {
            ADD => ("add", BinaryOp::Add),
            SUB => ("sub", BinaryOp::Sub),
            MUL => ("mul", BinaryOp::Mul),
            DIV => ("div", BinaryOp::Div),
            MOD => ("rem", BinaryOp::Mod),
            _ => unreachable!(),
        };
        let rhs_var = TypedExpr {
            kind: TypedExprKind::Var {
                id: VarId(1),
                is_global: false,
            },
            ty,
            span,
        };
        let expr = TypedExpr {
            kind: TypedExprKind::Binary {
                op: bin_op,
                lhs: Box::new(self_var),
                rhs: Box::new(rhs_var),
            },
            ty,
            span,
        };
        self.alloc_builtin_fn(
            format!("__builtin_{tname}_{mname}"),
            vec![
                (ParamMode::Val, "self".into(), ty),
                (ParamMode::Val, "rhs".into(), ty),
            ],
            ty,
            ty,
            mid,
            TypedBlock {
                owned_locals: Vec::new(),
                stmts: vec![TypedStmt::Return { value: Some(expr) }],
            },
        )
    }
}
