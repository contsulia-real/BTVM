use super::*;

const HASH_MOD: i64 = 28_000_000_000;
const HASH_PRIME: i64 = 131;

impl<'ast> Checker<'ast> {
    pub(super) fn build_builtin_hash(&mut self, ty: Type, mid: ModuleId) -> Vec<FuncSig> {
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
        if let Type::Struct(sid) = ty {
            let fields: Vec<(usize, u32, Type)> = self.types.structs[sid.0]
                .fields
                .iter()
                .enumerate()
                .map(|(i, f)| (i, f.offset_trits, f.ty))
                .collect();
            let id = FuncId(self.funcs.len());
            let mut locals = vec![TypedVar {
                id: VarId(0),
                name: "self".into(),
                ty,
                is_param: true,
                is_var: false,
                is_move_param: false,
                is_borrowed_ptr: false,
            }];
            let h_vid = VarId(1);
            locals.push(TypedVar {
                id: h_vid,
                name: "__h".into(),
                ty: Type::I27,
                is_param: false,
                is_var: true,
                is_move_param: false,
                is_borrowed_ptr: false,
            });
            let mut stmts = vec![TypedStmt::Assign {
                target: TypedPlace {
                    root: TypedPlaceRoot::Var {
                        id: h_vid,
                        is_global: false,
                    },
                    steps: Vec::new(),
                    ty: Type::I27,
                },
                value: TypedExpr {
                    kind: TypedExprKind::IntConst(0),
                    ty: Type::I27,
                    span,
                },
            }];
            let mod_e = TypedExpr {
                kind: TypedExprKind::IntConst(HASH_MOD),
                ty: Type::I27,
                span,
            };
            let prime_e = TypedExpr {
                kind: TypedExprKind::IntConst(HASH_PRIME),
                ty: Type::I27,
                span,
            };
            let h_var = TypedExpr {
                kind: TypedExprKind::Var {
                    id: h_vid,
                    is_global: false,
                },
                ty: Type::I27,
                span,
            };
            for (fidx, off, fty) in fields {
                let f_hash_id = self.impls.resolved[&(fty, HASH)].2[0].id;
                let fh = TypedExpr {
                    kind: TypedExprKind::Call {
                        func: f_hash_id,
                        args: vec![TypedExpr {
                            kind: TypedExprKind::FieldAccess {
                                base: Box::new(self_var.clone()),
                                field_idx: fidx,
                                offset_trits: off,
                            },
                            ty: fty,
                            span,
                        }],
                    },
                    ty: Type::I27,
                    span,
                };
                let h_mod = TypedExpr {
                    kind: TypedExprKind::Binary {
                        op: BinaryOp::Mod,
                        lhs: Box::new(h_var.clone()),
                        rhs: Box::new(mod_e.clone()),
                    },
                    ty: Type::I27,
                    span,
                };
                let fh_mod = TypedExpr {
                    kind: TypedExprKind::Binary {
                        op: BinaryOp::Mod,
                        lhs: Box::new(fh),
                        rhs: Box::new(mod_e.clone()),
                    },
                    ty: Type::I27,
                    span,
                };
                let mul = TypedExpr {
                    kind: TypedExprKind::Binary {
                        op: BinaryOp::Mul,
                        lhs: Box::new(h_mod),
                        rhs: Box::new(prime_e.clone()),
                    },
                    ty: Type::I27,
                    span,
                };
                let next_h = TypedExpr {
                    kind: TypedExprKind::Binary {
                        op: BinaryOp::Add,
                        lhs: Box::new(mul),
                        rhs: Box::new(fh_mod),
                    },
                    ty: Type::I27,
                    span,
                };
                stmts.push(TypedStmt::Assign {
                    target: TypedPlace {
                        root: TypedPlaceRoot::Var {
                            id: h_vid,
                            is_global: false,
                        },
                        steps: Vec::new(),
                        ty: Type::I27,
                    },
                    value: next_h,
                });
            }
            stmts.push(TypedStmt::Return { value: Some(h_var) });
            let symbol = format!("__builtin_{tname}_hash");
            let sig = FuncSig {
                id,
                owner_mod: mid.0,
                is_pub: true,
                symbol: symbol.clone(),
                is_variadic: false,
                params,
                return_type: Type::I27,
            };
            self.funcs.push(Some(TypedFunc {
                id,
                symbol,
                params: vec![VarId(0)],
                return_type: Type::I27,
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
            return vec![sig];
        }

        let expr = match ty {
            Type::I27 => self_var,
            Type::I3 | Type::I9 => TypedExpr {
                kind: TypedExprKind::Cast {
                    kind: CastKind::As,
                    expr: Box::new(self_var),
                    from_ty: ty,
                },
                ty: Type::I27,
                span,
            },
            Type::Bool => TypedExpr {
                kind: TypedExprKind::IfExpr {
                    cond: Box::new(self_var),
                    then_block: TypedBlock {
                        owned_locals: Vec::new(),
                        stmts: Vec::new(),
                    },
                    then_val: Box::new(TypedExpr {
                        kind: TypedExprKind::IntConst(1),
                        ty: Type::I27,
                        span,
                    }),
                    else_block: TypedBlock {
                        owned_locals: Vec::new(),
                        stmts: Vec::new(),
                    },
                    else_val: Box::new(TypedExpr {
                        kind: TypedExprKind::IntConst(0),
                        ty: Type::I27,
                        span,
                    }),
                },
                ty: Type::I27,
                span,
            },
            Type::Trit => TypedExpr {
                kind: TypedExprKind::MatchExpr {
                    scrutinee: Box::new(self_var),
                    consumes_scrutinee: false,
                    arms: [-1i8, 0, 1]
                        .into_iter()
                        .map(|v| TypedMatchArm {
                            pattern: TypedPattern::Trit(v),
                            pattern_owned_locals: Vec::new(),
                            body: TypedBlock {
                                owned_locals: Vec::new(),
                                stmts: Vec::new(),
                            },
                            result: Some(TypedExpr {
                                kind: TypedExprKind::IntConst(i64::from(v)),
                                ty: Type::I27,
                                span,
                            }),
                        })
                        .collect(),
                },
                ty: Type::I27,
                span,
            },
            Type::F27 | Type::F54 => TypedExpr {
                kind: TypedExprKind::RawHash(Box::new(self_var)),
                ty: Type::I27,
                span,
            },
            Type::String => TypedExpr {
                kind: TypedExprKind::StringOp {
                    op: StringOp::Hash,
                    args: vec![self_var],
                },
                ty: Type::I27,
                span,
            },
            Type::Enum(eid) => {
                let n = self.types.enums[eid.0].variants.len();
                let arms = (0..n)
                    .map(|idx| TypedMatchArm {
                        pattern: if idx + 1 == n {
                            TypedPattern::Wildcard
                        } else {
                            TypedPattern::EnumVariant {
                                enum_id: eid,
                                variant_idx: idx,
                                bindings: Vec::new(),
                            }
                        },
                        pattern_owned_locals: Vec::new(),
                        body: TypedBlock {
                            owned_locals: Vec::new(),
                            stmts: Vec::new(),
                        },
                        result: Some(TypedExpr {
                            kind: TypedExprKind::IntConst(idx as i64),
                            ty: Type::I27,
                            span,
                        }),
                    })
                    .collect();
                TypedExpr {
                    kind: TypedExprKind::MatchExpr {
                        scrutinee: Box::new(self_var),
                        consumes_scrutinee: false,
                        arms,
                    },
                    ty: Type::I27,
                    span,
                }
            }
            _ => unreachable!(),
        };
        let sig = self.alloc_builtin_fn(
            format!("__builtin_{tname}_hash"),
            params,
            Type::I27,
            ty,
            mid,
            TypedBlock {
                owned_locals: Vec::new(),
                stmts: vec![TypedStmt::Return { value: Some(expr) }],
            },
        );
        vec![sig]
    }
}
