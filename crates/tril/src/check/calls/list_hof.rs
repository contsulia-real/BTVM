use super::super::*;

mod builders;
mod sort;
use sort::EitherCmp;

pub(super) fn list_var_e(id: VarId, ty: Type, span: Span) -> TypedExpr {
    TypedExpr {
        kind: TypedExprKind::Var {
            id,
            is_global: false,
        },
        ty,
        span,
    }
}

pub(super) fn list_var_p(id: VarId, ty: Type) -> TypedPlace {
    TypedPlace {
        root: TypedPlaceRoot::Var {
            id,
            is_global: false,
        },
        steps: Vec::new(),
        ty,
    }
}

pub(super) fn list_typed_var(
    id: VarId,
    name: &str,
    ty: Type,
    is_param: bool,
    is_var: bool,
    is_move: bool,
) -> TypedVar {
    TypedVar {
        id,
        name: name.into(),
        ty,
        is_param,
        is_var,
        is_move_param: is_move,
        is_borrowed_ptr: false,
    }
}

pub(super) fn list_index_expr(
    target: TypedExpr,
    idx: TypedExpr,
    elem_ty: Type,
    elem_w: u32,
    span: Span,
) -> TypedExpr {
    TypedExpr {
        kind: TypedExprKind::ListIndex {
            target: Box::new(target),
            index: Box::new(idx),
            elem_width_trits: elem_w,
        },
        ty: elem_ty,
        span,
    }
}

pub(super) fn inc_stmt(var_id: VarId, span: Span) -> TypedStmt {
    TypedStmt::CompoundAssign {
        target: list_var_p(var_id, Type::I27),
        op: BinaryOp::Add,
        value: TypedExpr {
            kind: TypedExprKind::IntConst(1),
            ty: Type::I27,
            span,
        },
    }
}

pub(super) fn int_c(v: i64, span: Span) -> TypedExpr {
    TypedExpr {
        kind: TypedExprKind::IntConst(v),
        ty: Type::I27,
        span,
    }
}

pub(super) fn bin_e(
    op: BinaryOp,
    lhs: TypedExpr,
    rhs: TypedExpr,
    ty: Type,
    span: Span,
) -> TypedExpr {
    TypedExpr {
        kind: TypedExprKind::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        },
        ty,
        span,
    }
}

impl<'a, 'ast> FnChecker<'a, 'ast> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_list_hof_method(
        &mut self,
        recv_typed: TypedExpr,
        recv_is_move: bool,
        lid: ListId,
        elem_ty: Type,
        method: &str,
        explicit_args: &[Expr],
        generics: &[TypeArg],
        hint: Option<Type>,
        span: Span,
        is_infix: bool,
    ) -> Result<Option<TypedExpr>, CompileError> {
        if self.in_global_init {
            return Err(CompileError::new(
                span,
                format!("`list.{method}()` cannot be used inside global initializers"),
            ));
        }
        if is_infix {
            return Err(CompileError::new(
                span,
                format!("`list.{method}` cannot be used as an infix operator"),
            ));
        }
        let list_ty = recv_typed.ty;
        let is_var_method = matches!(method, "for_each_mut" | "sort" | "sort_by");
        let recv_path = if is_var_method {
            if recv_is_move {
                return Err(CompileError::new(
                    span,
                    format!("cannot pass `move` to mutable `var self` method `list.{method}`"),
                ));
            }
            self.validate_mutable_lvalue_from_typed(&recv_typed)?
        } else {
            if recv_is_move {
                return Err(CompileError::new(
                    span,
                    format!("cannot pass `move` to borrowed `self` method `list.{method}`"),
                ));
            }
            self.extract_path_from_typed_expr(&recv_typed)
        };
        let guard_reason = if is_var_method {
            "mutable list method receiver"
        } else {
            "list method receiver"
        };

        let resolve_opt_generic =
            |this: &mut Self, g: &[TypeArg]| -> Result<Option<Type>, CompileError> {
                if g.len() > 1 {
                    return Err(CompileError::new(
                        span,
                        format!("`list.{method}` accepts at most 1 generic type argument"),
                    ));
                }
                if let Some(arg) = g.first() {
                    let TypeArg::Type(tr) = arg else {
                        return Err(CompileError::new(
                            span,
                            format!("`list.{method}` generic argument must be a type"),
                        ));
                    };
                    let ty = resolve_type(
                        tr,
                        ModuleId(this.scope.mod_id),
                        this.all_scopes,
                        this.checker,
                        &this.subst,
                        true,
                        this.mono_depth,
                    )?;
                    if ty == Type::Unit {
                        return Err(CompileError::new(
                            span,
                            format!("`list.{method}` type argument cannot be `unit`"),
                        ));
                    }
                    Ok(Some(ty))
                } else {
                    Ok(None)
                }
            };

        match method {
            "for_each" | "for_each_mut" => {
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!("`list.{method}(f)` expects 1 argument"),
                    ));
                }
                let pmode = if method == "for_each_mut" {
                    ParamMode::Var
                } else {
                    ParamMode::Val
                };
                let (f_typed, fid) = self.with_borrow_guard(
                    recv_path.clone(),
                    is_var_method,
                    guard_reason,
                    span,
                    |this| {
                        this.check_callable_arg(
                            &explicit_args[0],
                            &[(pmode, elem_ty)],
                            Some(Type::Unit),
                            span,
                        )
                    },
                )?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                let sig = self.build_or_get_for_each(
                    lid,
                    list_ty,
                    elem_ty,
                    fid,
                    method == "for_each_mut",
                );
                self.hold_expr_borrows(&recv_typed);
                self.hold_expr_borrows(&f_typed);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::Call {
                        func: sig.id,
                        args: vec![recv_typed, f_typed],
                    },
                    ty: Type::Unit,
                    span,
                }))
            }
            "map" => {
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(span, "`list.map(f)` expects 1 argument"));
                }
                let explicit_u = resolve_opt_generic(self, generics)?;
                let ret_hint = explicit_u.or_else(|| match hint {
                    Some(Type::List(hlid)) => Some(self.checker.types.lists[hlid.0].elem),
                    _ => None,
                });
                let (f_typed, fid) =
                    self.with_borrow_guard(recv_path.clone(), false, guard_reason, span, |this| {
                        this.check_callable_arg(
                            &explicit_args[0],
                            &[(ParamMode::Val, elem_ty)],
                            ret_hint,
                            span,
                        )
                    })?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                let out_elem = self.checker.types.func_type_def(fid).return_type;
                if out_elem == Type::Unit {
                    return Err(CompileError::new(
                        span,
                        "`list.map` callback cannot return `unit`",
                    ));
                }
                let out_lid = self
                    .checker
                    .types
                    .intern_list_checked(out_elem)
                    .map_err(|m| CompileError::new(span, m))?;
                let out_ty = Type::List(out_lid);
                let sig =
                    self.build_or_get_map(lid, list_ty, elem_ty, out_lid, out_ty, out_elem, fid);
                self.hold_expr_borrows(&recv_typed);
                self.hold_expr_borrows(&f_typed);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::Call {
                        func: sig.id,
                        args: vec![recv_typed, f_typed],
                    },
                    ty: out_ty,
                    span,
                }))
            }
            "filter" => {
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        "`list.filter(f)` expects 1 argument",
                    ));
                }
                let elem_clone_fn = if self.checker.types.is_move(elem_ty) {
                    let sigs = self.checker.require_iface_impl(
                        elem_ty,
                        CLONE,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.mono_depth,
                        span,
                    )?;
                    Some(sigs[0].id)
                } else {
                    None
                };
                let (f_typed, fid) =
                    self.with_borrow_guard(recv_path.clone(), false, guard_reason, span, |this| {
                        this.check_callable_arg(
                            &explicit_args[0],
                            &[(ParamMode::Val, elem_ty)],
                            Some(Type::Bool),
                            span,
                        )
                    })?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                let sig = self.build_or_get_filter(lid, list_ty, elem_ty, fid, elem_clone_fn);
                self.hold_expr_borrows(&recv_typed);
                self.hold_expr_borrows(&f_typed);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::Call {
                        func: sig.id,
                        args: vec![recv_typed, f_typed],
                    },
                    ty: list_ty,
                    span,
                }))
            }
            "fold" => {
                if explicit_args.len() != 2 {
                    return Err(CompileError::new(
                        span,
                        "`list.fold(init, f)` expects 2 arguments",
                    ));
                }
                let explicit_u = resolve_opt_generic(self, generics)?;
                let u_hint = explicit_u.or(hint);
                let (init_typed, f_typed, fid, u_ty) =
                    self.with_borrow_guard(recv_path.clone(), false, guard_reason, span, |this| {
                        let raw_init = this.check_expr_consume(&explicit_args[0], u_hint)?;
                        let init_coerced = if let Some(uh) = u_hint {
                            this.coerce_to(raw_init, uh, explicit_args[0].span)?
                        } else {
                            raw_init
                        };
                        let u_ty = init_coerced.ty;
                        if u_ty == Type::Unit {
                            return Err(CompileError::new(
                                explicit_args[0].span,
                                "`list.fold` accumulator cannot have type `unit`",
                            ));
                        }
                        let (f_typed, fid) = this.check_callable_arg(
                            &explicit_args[1],
                            &[(ParamMode::Val, u_ty), (ParamMode::Val, elem_ty)],
                            Some(u_ty),
                            span,
                        )?;
                        Ok((init_coerced, f_typed, fid, u_ty))
                    })?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                let sig = self.build_or_get_fold(lid, list_ty, elem_ty, u_ty, fid);
                self.hold_expr_borrows(&recv_typed);
                self.hold_expr_borrows(&init_typed);
                self.hold_expr_borrows(&f_typed);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::Call {
                        func: sig.id,
                        args: vec![recv_typed, init_typed, f_typed],
                    },
                    ty: u_ty,
                    span,
                }))
            }
            "find" => {
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(span, "`list.find(f)` expects 1 argument"));
                }
                let Some(opt_geid) = self.checker.std_option_enum else {
                    return Err(CompileError::new(
                        span,
                        "`std.option.Option` is not loaded in this compilation",
                    ));
                };
                let elem_clone_fn = if self.checker.types.is_move(elem_ty) {
                    let sigs = self.checker.require_iface_impl(
                        elem_ty,
                        CLONE,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.mono_depth,
                        span,
                    )?;
                    Some(sigs[0].id)
                } else {
                    None
                };
                let opt_eid = self.checker.instantiate_enum(
                    opt_geid,
                    vec![MonoArg::Type(elem_ty)],
                    self.all_scopes,
                    self.mono_depth,
                    true,
                    span,
                )?;
                let opt_ty = Type::Enum(opt_eid);
                let (f_typed, fid) =
                    self.with_borrow_guard(recv_path.clone(), false, guard_reason, span, |this| {
                        this.check_callable_arg(
                            &explicit_args[0],
                            &[(ParamMode::Val, elem_ty)],
                            Some(Type::Bool),
                            span,
                        )
                    })?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                let sig = self.build_or_get_find(
                    lid,
                    list_ty,
                    elem_ty,
                    opt_eid,
                    opt_ty,
                    fid,
                    elem_clone_fn,
                );
                self.hold_expr_borrows(&recv_typed);
                self.hold_expr_borrows(&f_typed);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::Call {
                        func: sig.id,
                        args: vec![recv_typed, f_typed],
                    },
                    ty: opt_ty,
                    span,
                }))
            }
            "any" | "all" => {
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!("`list.{method}(f)` expects 1 argument"),
                    ));
                }
                let (f_typed, fid) =
                    self.with_borrow_guard(recv_path.clone(), false, guard_reason, span, |this| {
                        this.check_callable_arg(
                            &explicit_args[0],
                            &[(ParamMode::Val, elem_ty)],
                            Some(Type::Bool),
                            span,
                        )
                    })?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                let sig = self.build_or_get_any_all(lid, list_ty, elem_ty, fid, method == "any");
                self.hold_expr_borrows(&recv_typed);
                self.hold_expr_borrows(&f_typed);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::Call {
                        func: sig.id,
                        args: vec![recv_typed, f_typed],
                    },
                    ty: Type::Bool,
                    span,
                }))
            }
            "sort" => {
                if !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`list.sort()` takes 0 arguments"));
                }
                let ord_sigs = self.checker.require_iface_impl(
                    elem_ty,
                    ORD,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.mono_depth,
                    span,
                )?;
                let sig = self.build_or_get_sort(
                    lid,
                    list_ty,
                    elem_ty,
                    EitherCmp::Direct(ord_sigs[0].id),
                );
                self.hold_expr_borrows(&recv_typed);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::Call {
                        func: sig.id,
                        args: vec![recv_typed],
                    },
                    ty: Type::Unit,
                    span,
                }))
            }
            "sort_by" => {
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        "`list.sort_by(cmp)` expects 1 argument",
                    ));
                }
                let (cmp_typed, fid) =
                    self.with_borrow_guard(recv_path.clone(), true, guard_reason, span, |this| {
                        this.check_callable_arg(
                            &explicit_args[0],
                            &[(ParamMode::Val, elem_ty), (ParamMode::Val, elem_ty)],
                            Some(Type::Trit),
                            span,
                        )
                    })?;
                self.ensure_recv_still_live(recv_path, method, span)?;
                let sig = self.build_or_get_sort(lid, list_ty, elem_ty, EitherCmp::Closure(fid));
                self.hold_expr_borrows(&recv_typed);
                self.hold_expr_borrows(&cmp_typed);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::Call {
                        func: sig.id,
                        args: vec![recv_typed, cmp_typed],
                    },
                    ty: Type::Unit,
                    span,
                }))
            }
            _ => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn alloc_list_helper_fn(
        &mut self,
        symbol: String,
        params: Vec<(ParamMode, String, Type)>,
        extra_locals: Vec<TypedVar>,
        owned_locals: Vec<VarId>,
        return_type: Type,
        list_ty: Type,
        stmts: Vec<TypedStmt>,
    ) -> FuncSig {
        let span = Span::default();
        let id = FuncId(self.checker.funcs.len());
        let mut locals = Vec::with_capacity(params.len() + extra_locals.len());
        let mut param_ids = Vec::with_capacity(params.len());
        for (idx, (mode, pname, pty)) in params.iter().enumerate() {
            let vid = VarId(idx);
            param_ids.push(vid);
            locals.push(list_typed_var(
                vid,
                pname,
                *pty,
                true,
                *mode == ParamMode::Var,
                *mode == ParamMode::Move,
            ));
        }
        locals.extend(extra_locals);
        let sig = FuncSig {
            id,
            owner_mod: self.scope.mod_id,
            is_pub: true,
            symbol: symbol.clone(),
            is_variadic: false,
            params,
            return_type,
        };
        self.checker.funcs.push(Some(TypedFunc {
            id,
            symbol,
            params: param_ids,
            return_type,
            locals,
            body: TypedBlock {
                owned_locals,
                stmts,
            },
            extern_link: None,
            mod_id: None,
            span,
            source_file: None,
            closure_captures: Vec::new(),
        }));
        self.checker.method_targets.insert(id, list_ty);
        sig
    }
}
