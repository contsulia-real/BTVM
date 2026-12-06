use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(in crate::check) fn check_ptr_builtin_method(
        &mut self,
        recv_typed: TypedExpr,
        pid: crate::types::PtrId,
        method: &str,
        explicit_args: &[Expr],
        span: Span,
        is_infix: bool,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let pdef = self.checker.types.ptrs[pid.0].clone();
        match method {
            "is_null" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`ptr.is_null()` takes 0 arguments"));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::PtrIsNull {
                        ptr: Box::new(recv_typed),
                    },
                    ty: Type::Bool,
                    span,
                }))
            }
            "addr" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`ptr.addr()` takes 0 arguments"));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::PtrAddr {
                        ptr: Box::new(recv_typed),
                    },
                    ty: Type::I27,
                    span,
                }))
            }
            "offset" => {
                if !self.in_unsafe {
                    return Err(CompileError::new(
                        span,
                        "`ptr.offset(...)` requires an `unsafe { ... }` block",
                    ));
                }
                if pdef.nullable {
                    return Err(CompileError::new(
                        span,
                        "cannot call `.offset()` on nullable pointer `ptr<T>?`",
                    ));
                }
                if pdef.elem == Type::Unit {
                    return Err(CompileError::new(
                        span,
                        "cannot compute pointer offset on `ptr<unit>`",
                    ));
                }
                if is_infix || explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        "`ptr.offset(count)` expects 1 integer argument",
                    ));
                }
                let cnt = self.check_expr(&explicit_args[0], Some(Type::I27))?;
                if !cnt.ty.is_int() {
                    return Err(CompileError::new(
                        explicit_args[0].span,
                        format!(
                            "`ptr.offset` expects balanced integer count, found `{}`",
                            self.checker.types.type_name(cnt.ty)
                        ),
                    ));
                }
                let cnt_i27 = self.coerce_to(cnt, Type::I27, explicit_args[0].span)?;
                let stride = self.checker.types.width_trits(pdef.elem);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::PtrOffset {
                        ptr: Box::new(recv_typed),
                        count: Box::new(cnt_i27),
                        elem_width_trits: stride,
                    },
                    ty: Type::Ptr(pid),
                    span,
                }))
            }
            _ => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::check) fn check_list_builtin_method(
        &mut self,
        recv_typed: TypedExpr,
        recv_is_move: bool,
        method: &str,
        explicit_args: &[Expr],
        generics: &[TypeArg],
        hint: Option<Type>,
        span: Span,
        is_infix: bool,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let Type::List(lid) = recv_typed.ty else {
            unreachable!("check_list_builtin_method requires Type::List receiver");
        };
        if !generics.is_empty() && !matches!(method, "map" | "fold") {
            return Err(CompileError::new(
                span,
                format!("built-in method `list.{method}` does not take generic parameters"),
            ));
        }
        let ldef = self.checker.types.lists[lid.0].clone();
        let err_struct = Type::Struct(self.checker.types.error_struct);
        let require_var_recv = |this: &Self| -> Result<Option<PlacePath>, CompileError> {
            if recv_is_move {
                return Err(CompileError::new(
                    span,
                    format!("cannot pass `move` to mutable `var self` method `list.{method}`"),
                ));
            }
            this.validate_mutable_lvalue_from_typed(&recv_typed)
        };
        match method {
            "len" | "cap" | "data_addr" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!("`list.{method}()` takes 0 arguments"),
                    ));
                }
                let op = match method {
                    "len" => ListOp::Len,
                    "cap" => ListOp::Cap,
                    _ => ListOp::DataAddr,
                };
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::I27,
                    span,
                }))
            }
            "is_empty" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        "`list.is_empty()` takes 0 arguments",
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::IsEmpty,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::Bool,
                    span,
                }))
            }
            "sum" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`list.sum()` cannot be used inside global initializers",
                    ));
                }
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`list.sum()` takes 0 arguments"));
                }
                if !ldef.elem.is_int() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`list.sum()` requires balanced integer elements, found `{}`",
                            self.checker.types.type_name(recv_typed.ty)
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Sum,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: ldef.elem,
                    span,
                }))
            }
            "push" | "try_push" => {
                let recv_path = require_var_recv(self)?;
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`list.{method}` expects 1 argument (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                let item = self.with_borrow_guard(
                    recv_path.clone(),
                    false,
                    "list push receiver",
                    span,
                    |this| this.check_expr_consume(&explicit_args[0], Some(ldef.elem)),
                )?;
                if self.reachable
                    && let Some(PlacePath {
                        root: (id, false), ..
                    }) = recv_path
                    && !self.init.must_live.contains(&id)
                {
                    return Err(CompileError::new(
                        span,
                        "list receiver was moved while evaluating push argument",
                    ));
                }
                let item = self.coerce_to(item, ldef.elem, explicit_args[0].span)?;
                let (op, ret_ty) = if method == "push" {
                    (ListOp::Push, Type::Unit)
                } else {
                    let res_id = self.checker.types.intern_result(Type::Unit, err_struct);
                    (ListOp::TryPush, Type::Enum(res_id))
                };
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op,
                        list_id: lid,
                        args: vec![recv_typed, item],
                    },
                    ty: ret_ty,
                    span,
                }))
            }
            "pop" => {
                require_var_recv(self)?;
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`list.pop()` takes 0 arguments"));
                }
                let res_id = self.checker.types.intern_result(ldef.elem, err_struct);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Pop,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::Enum(res_id),
                    span,
                }))
            }
            "clear" => {
                require_var_recv(self)?;
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`list.clear()` takes 0 arguments"));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Clear,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::Unit,
                    span,
                }))
            }
            "insert" | "remove" | "swap" | "reserve" | "clone" | "extend" => self
                .check_list_extra_method(
                    recv_typed,
                    recv_is_move,
                    lid,
                    ldef.elem,
                    method,
                    explicit_args,
                    span,
                    is_infix,
                ),
            "for_each" | "for_each_mut" | "map" | "filter" | "fold" | "find" | "any" | "all"
            | "sort" | "sort_by" => self.check_list_hof_method(
                recv_typed,
                recv_is_move,
                lid,
                ldef.elem,
                method,
                explicit_args,
                generics,
                hint,
                span,
                is_infix,
            ),
            _ => Ok(None),
        }
    }

    pub(in crate::check) fn check_vec_builtin_method(
        &mut self,
        recv_typed: TypedExpr,
        vid: VecId,
        method: &str,
        explicit_args: &[Expr],
        span: Span,
        is_infix: bool,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let vdef = self.checker.types.vecs[vid.0].clone();
        match method {
            "len" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`vec.len()` takes 0 arguments (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::VecLen {
                        vec: Box::new(recv_typed),
                        len: vdef.len,
                    },
                    ty: Type::I27,
                    span,
                }))
            }
            "sum" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`vec.sum()` cannot be used inside global initializers",
                    ));
                }
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`vec.sum()` takes 0 arguments (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                if !vdef.elem.is_int() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`sum()` requires balanced integer vector elements, found `{}`",
                            self.checker.types.type_name(recv_typed.ty)
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::VecSum {
                        vec: Box::new(recv_typed),
                        vec_id: vid,
                    },
                    ty: vdef.elem,
                    span,
                }))
            }
            "dot" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`dot` cannot be used inside global initializers",
                    ));
                }
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`dot` expects 1 vector argument (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                if !vdef.elem.is_int() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`dot` requires balanced integer vectors, found `{}`",
                            self.checker.types.type_name(recv_typed.ty)
                        ),
                    ));
                }
                let rhs = self.check_expr(&explicit_args[0], Some(Type::Vec(vid)))?;
                if rhs.ty != Type::Vec(vid) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`dot` operand type mismatch: expected `{}`, found `{}`",
                            self.checker.types.type_name(Type::Vec(vid)),
                            self.checker.types.type_name(rhs.ty)
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::VecDot {
                        lhs: Box::new(recv_typed),
                        rhs: Box::new(rhs),
                        vec_id: vid,
                    },
                    ty: vdef.elem,
                    span,
                }))
            }
            "tdot" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`tdot` cannot be used inside global initializers",
                    ));
                }
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`tdot` expects 1 vector argument (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                if vdef.elem == Type::Trit {
                    let rhs = self.check_expr(&explicit_args[0], None)?;
                    let Type::Vec(rvid) = rhs.ty else {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "`tdot` requires an integer vector matching length {}, found `{}`",
                                vdef.len,
                                self.checker.types.type_name(rhs.ty)
                            ),
                        ));
                    };
                    let rv = self.checker.types.vecs[rvid.0].clone();
                    if rv.len != vdef.len || !rv.elem.is_int() {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "`tdot` incompatible operands `{}` and `{}`",
                                self.checker.types.type_name(Type::Vec(vid)),
                                self.checker.types.type_name(rhs.ty)
                            ),
                        ));
                    }
                    let (int_vec_id, int_is_lhs, out_ty) = if rv.elem == Type::Trit {
                        (vid, true, Type::Trit)
                    } else {
                        (rvid, false, rv.elem)
                    };
                    Ok(Some(TypedExpr {
                        kind: TypedExprKind::VecTDot {
                            lhs: Box::new(recv_typed),
                            rhs: Box::new(rhs),
                            int_vec_id,
                            int_is_lhs,
                        },
                        ty: out_ty,
                        span,
                    }))
                } else if vdef.elem.is_int() {
                    let trit_vid = self
                        .checker
                        .types
                        .intern_vec_checked(Type::Trit, vdef.len)
                        .map_err(|m| CompileError::new(span, m))?;
                    let expected_trit_ty = Type::Vec(trit_vid);
                    let rhs = self.check_expr(&explicit_args[0], Some(expected_trit_ty))?;
                    if rhs.ty != expected_trit_ty {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "`tdot` with `{}` expects `{}`, found `{}`",
                                self.checker.types.type_name(Type::Vec(vid)),
                                self.checker.types.type_name(expected_trit_ty),
                                self.checker.types.type_name(rhs.ty)
                            ),
                        ));
                    }
                    Ok(Some(TypedExpr {
                        kind: TypedExprKind::VecTDot {
                            lhs: Box::new(recv_typed),
                            rhs: Box::new(rhs),
                            int_vec_id: vid,
                            int_is_lhs: true,
                        },
                        ty: vdef.elem,
                        span,
                    }))
                } else {
                    Err(CompileError::new(
                        span,
                        format!(
                            "`tdot` requires integer and `trit` vectors, found `{}`",
                            self.checker.types.type_name(Type::Vec(vid))
                        ),
                    ))
                }
            }
            _ => Ok(None),
        }
    }

    pub(in crate::check) fn result_constructor(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let (receiver, member, args): (Option<&Expr>, &str, &[Expr]) = match &expr.kind {
            ExprKind::MemberAccess { target, member } => (Some(target), member, &[]),
            ExprKind::MemberCall {
                target,
                member,
                args,
                generics,
            } if generics.is_empty() => (Some(target), member, args),
            ExprKind::Ident(name) => (None, name, &[]),
            ExprKind::Call {
                callee,
                args,
                generics,
            } if generics.is_empty() => match &callee.kind {
                ExprKind::Ident(name) => (None, name, args),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let idx = match member {
            "Ok" => 0,
            "Err" => 1,
            _ => return Ok(None),
        };
        let ty = match receiver.map(|e| &e.kind) {
            Some(ExprKind::GenericInst { target, generics }) if matches!(&target.kind,ExprKind::Ident(n) if n=="Result") => {
                resolve_type(
                    &TypeRef::named(vec!["Result".into()], generics.clone(), expr.span),
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
                )?
            }
            Some(ExprKind::Ident(n)) if n == "Result" => hint.ok_or_else(|| {
                CompileError::new(expr.span, "Result constructor needs a Result type context")
            })?,
            None if !self.has_value(member) => match hint {
                Some(ty) => ty,
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
        let Type::Enum(eid) = ty else {
            return Ok(None);
        };
        if self.checker.types.result_types(eid).is_none() {
            return Ok(None);
        }
        let fields = self.checker.types.enums[eid.0].variants[idx].fields.clone();
        if args.len() != fields.len() {
            return Err(CompileError::new(
                expr.span,
                format!("{member} expects {} arguments", fields.len()),
            ));
        }
        let mut values = Vec::new();
        for (a, f) in args.iter().zip(fields) {
            let checked = self.check_expr_consume(a, Some(f.ty))?;
            values.push((f.offset_trits, self.coerce_to(checked, f.ty, a.span)?));
        }
        Ok(Some(TypedExpr {
            kind: TypedExprKind::EnumConstruct {
                enum_id: eid,
                variant_idx: idx,
                args: values,
            },
            ty,
            span: expr.span,
        }))
    }
}
