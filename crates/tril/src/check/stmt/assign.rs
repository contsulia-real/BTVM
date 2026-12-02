use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(in crate::check) fn resolve_assign_place(
        &mut self,
        target: &AssignTarget,
    ) -> Result<(TypedPlace, Option<PlacePath>, bool, bool, String), CompileError> {
        let mut path_steps = Vec::new();
        let mut place_steps = Vec::new();
        let (place_root, var_root_pair, root_is_var, interior_root_var, mut cur_ty, label_name) =
            match &target.root {
                AssignRoot::Ident(base) => {
                    if let Some(entry) = self.lookup_local_only(base) {
                        let interior_ok = self.root_allows_interior_mut(entry.id, false);
                        (
                            TypedPlaceRoot::Var {
                                id: entry.id,
                                is_global: false,
                            },
                            Some((entry.id, false)),
                            entry.is_var,
                            interior_ok,
                            entry.ty,
                            base.clone(),
                        )
                    } else if let Some(entry) = self.lookup_global(base, target.span)? {
                        let interior_ok = self.root_allows_interior_mut(entry.id, true);
                        (
                            TypedPlaceRoot::Var {
                                id: entry.id,
                                is_global: true,
                            },
                            Some((entry.id, true)),
                            entry.is_var,
                            interior_ok,
                            entry.ty,
                            base.clone(),
                        )
                    } else {
                        return Err(CompileError::new(
                            target.span,
                            format!("unknown variable '{base}'"),
                        ));
                    }
                }
                AssignRoot::Deref(ptr_expr) => {
                    if !self.in_unsafe {
                        return Err(CompileError::new(
                            target.span,
                            "pointer dereference write requires an `unsafe { ... }` block",
                        ));
                    }
                    let ptr_typed = self.check_expr(ptr_expr, None)?;
                    let Type::Ptr(pid) = ptr_typed.ty else {
                        return Err(CompileError::new(
                            ptr_expr.span,
                            format!(
                                "cannot dereference non-pointer type `{}`",
                                self.checker.types.type_name(ptr_typed.ty)
                            ),
                        ));
                    };
                    let pdef = self.checker.types.ptr_def(pid).clone();
                    if pdef.nullable {
                        return Err(CompileError::new(
                            ptr_expr.span,
                            "cannot dereference nullable pointer `ptr<T>?` directly",
                        ));
                    }
                    if !pdef.is_var {
                        return Err(CompileError::new(
                            target.span,
                            "cannot write through read-only `ptr<T>` (requires `var ptr<T>`)",
                        ));
                    }
                    if pdef.elem == Type::Unit {
                        return Err(CompileError::new(
                            ptr_expr.span,
                            "cannot dereference `ptr<unit>`",
                        ));
                    }
                    (
                        TypedPlaceRoot::Deref(Box::new(ptr_typed)),
                        None,
                        true,
                        true,
                        pdef.elem,
                        "*ptr".to_string(),
                    )
                }
            };

        let mut all_fields_var = true;
        for step in &target.steps {
            match step {
                AssignStep::Field(fname, fspan) => {
                    let Type::Struct(sid) = cur_ty else {
                        return Err(CompileError::new(
                            *fspan,
                            format!(
                                "cannot access field '{fname}' on non-struct type `{}`",
                                self.checker.types.type_name(cur_ty)
                            ),
                        ));
                    };
                    let sdef = &self.checker.types.structs[sid.0];
                    let Some((fidx, fdef)) = sdef
                        .fields
                        .iter()
                        .enumerate()
                        .find(|(_, f)| &f.name == fname)
                    else {
                        return Err(CompileError::new(
                            *fspan,
                            format!("struct `{}` has no field '{fname}'", sdef.name),
                        ));
                    };
                    if sdef.owner_mod != self.scope.mod_id && !fdef.is_pub {
                        return Err(CompileError::new(
                            *fspan,
                            format!("field '{fname}' of struct `{}` is private", sdef.name),
                        ));
                    }
                    path_steps.push(PathStep::Field(fidx));
                    place_steps.push(TypedPlaceStep::StaticOffset(fdef.offset_trits));
                    cur_ty = fdef.ty;
                    all_fields_var &= fdef.is_var;
                }
                AssignStep::Index(idx_expr, ispan) => {
                    let guard_path =
                        if matches!(cur_ty, Type::List(_)) || self.checker.types.is_move(cur_ty) {
                            var_root_pair.map(|root| PlacePath {
                                root,
                                steps: path_steps.clone(),
                            })
                        } else {
                            None
                        };
                    let idx_checked = self.with_borrow_guard(
                        guard_path,
                        false,
                        "index target",
                        *ispan,
                        |this| this.check_expr(idx_expr, Some(Type::I27)),
                    )?;
                    if !idx_checked.ty.is_int() {
                        return Err(CompileError::new(
                            idx_expr.span,
                            format!(
                                "index must be a balanced integer, found `{}`",
                                self.checker.types.type_name(idx_checked.ty)
                            ),
                        ));
                    }
                    let idx_i27 = self.coerce_to(idx_checked, Type::I27, idx_expr.span)?;
                    match cur_ty {
                        Type::Vec(vid) => {
                            let vdef = self.checker.types.vecs[vid.0].clone();
                            if let Some(k) = extract_const_vec_index(&idx_i27, vdef.len) {
                                path_steps.push(PathStep::ConstIndex(k));
                                place_steps
                                    .push(TypedPlaceStep::StaticOffset(k * vdef.elem_width_trits));
                            } else {
                                path_steps.push(PathStep::DynIndex);
                                place_steps.push(TypedPlaceStep::DynamicIndex {
                                    index: Box::new(idx_i27),
                                    len: vdef.len,
                                    elem_width_trits: vdef.elem_width_trits,
                                });
                            }
                            cur_ty = vdef.elem;
                        }
                        Type::List(lid) => {
                            let ldef = self.checker.types.lists[lid.0].clone();
                            path_steps.push(PathStep::DynIndex);
                            place_steps.push(TypedPlaceStep::ListDynamicIndex {
                                index: Box::new(idx_i27),
                                elem_width_trits: ldef.elem_width_trits,
                            });
                            cur_ty = ldef.elem;
                        }
                        _ => {
                            return Err(CompileError::new(
                                *ispan,
                                format!(
                                    "cannot index into non-vector/non-list type `{}`",
                                    self.checker.types.type_name(cur_ty)
                                ),
                            ));
                        }
                    }
                }
            }
        }

        let typed_place = TypedPlace {
            root: place_root,
            steps: place_steps,
            ty: cur_ty,
        };
        let path_opt = var_root_pair.map(|root| PlacePath {
            root,
            steps: path_steps,
        });
        Ok((
            typed_place,
            path_opt,
            root_is_var && all_fields_var,
            interior_root_var && all_fields_var,
            label_name,
        ))
    }

    pub(super) fn check_assign_or_binding_stmt(
        &mut self,
        stmt: &Stmt,
    ) -> Result<Vec<TypedStmt>, CompileError> {
        match stmt {
            Stmt::Binding(bind) => {
                if self.name_in_current_scope(&bind.name) {
                    let mut err = CompileError::new(
                        bind.span,
                        format!("duplicate declaration '{}'", bind.name),
                    );
                    if let Some(prev) = self.local_scopes.last().and_then(|s| s.get(&bind.name))
                        && prev.decl_span.line > 0
                    {
                        err = err.with_note(
                            prev.decl_span,
                            format!("previous declaration of '{}' here", bind.name),
                        );
                    }
                    return Err(err);
                }
                let explicit_ty = match &bind.ty {
                    Some(tr) => Some(resolve_type(
                        tr,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.checker,
                        &self.subst,
                        true,
                        self.mono_depth,
                    )?),
                    None => None,
                };
                if explicit_ty == Some(Type::Unit) {
                    return Err(CompileError::new(
                        bind.span,
                        "variables cannot have type `unit`",
                    ));
                }
                let mut out = Vec::new();
                match (explicit_ty, &bind.init) {
                    (Some(t), Some(init)) => {
                        let e = self.check_expr_consume(init, Some(t))?;
                        let coerced = self.coerce_to(e, t, init.span)?;
                        let id = self.alloc_local(bind, t);
                        if self.reachable {
                            self.init.mark_init(id);
                            self.move_spans.remove(&id);
                        }
                        out.push(TypedStmt::Assign {
                            target: TypedPlace {
                                root: TypedPlaceRoot::Var {
                                    id,
                                    is_global: false,
                                },
                                steps: Vec::new(),
                                ty: t,
                            },
                            value: coerced,
                        });
                    }
                    (None, Some(init)) => {
                        let e = self.check_expr_consume(init, None)?;
                        if e.ty == Type::Unit {
                            return Err(CompileError::new(
                                bind.span,
                                "cannot bind `unit` expression to variable",
                            ));
                        }
                        let t = e.ty;
                        let id = self.alloc_local(bind, t);
                        if self.reachable {
                            self.init.mark_init(id);
                            self.move_spans.remove(&id);
                        }
                        out.push(TypedStmt::Assign {
                            target: TypedPlace {
                                root: TypedPlaceRoot::Var {
                                    id,
                                    is_global: false,
                                },
                                steps: Vec::new(),
                                ty: t,
                            },
                            value: e,
                        });
                    }
                    (Some(t), None) => {
                        self.alloc_local(bind, t);
                    }
                    (None, None) => {
                        return Err(CompileError::new(
                            bind.span,
                            "uninitialized variable must specify `: Type`",
                        ));
                    }
                }
                Ok(out)
            }
            Stmt::Assign {
                target,
                op,
                value,
                span,
            } => {
                let (place, path_opt, is_fully_var, can_mutate_interior, label_name) =
                    self.resolve_assign_place(target)?;
                let has_projection = !place.steps.is_empty();
                let list_guard_path = if place
                    .steps
                    .iter()
                    .any(|s| matches!(s, TypedPlaceStep::ListDynamicIndex { .. }))
                {
                    path_opt.clone()
                } else {
                    None
                };

                if *op == AssignOp::Assign {
                    match &place.root {
                        TypedPlaceRoot::Deref(_) => {
                            if !can_mutate_interior {
                                return Err(CompileError::new(
                                    *span,
                                    "cannot mutate immutable `val` field through dereference",
                                ));
                            }
                            let e = self.check_expr_consume(value, Some(place.ty))?;
                            let coerced = self.coerce_to(e, place.ty, *span)?;
                            Ok(vec![TypedStmt::Assign {
                                target: place,
                                value: coerced,
                            }])
                        }
                        TypedPlaceRoot::Var { id, is_global } => {
                            let id = *id;
                            let is_global = *is_global;
                            if let Some(ref tp) = path_opt {
                                self.check_exclusive_borrow(tp, *span, "mutate")?;
                            }
                            if has_projection {
                                if !is_global && !self.init.must_live.contains(&id) {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "variable '{label_name}' may be uninitialized or moved before projected write"
                                        ),
                                    ));
                                }
                                if !can_mutate_interior {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "cannot mutate immutable `val` binding or field in '{label_name}'"
                                        ),
                                    ));
                                }
                                let e = self.with_borrow_guard(
                                    list_guard_path,
                                    false,
                                    "list element assignment target",
                                    *span,
                                    |this| this.check_expr_consume(value, Some(place.ty)),
                                )?;
                                let coerced = self.coerce_to(e, place.ty, *span)?;
                                if self.reachable
                                    && !is_global
                                    && !self.init.must_live.contains(&id)
                                {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "variable '{label_name}' was moved while evaluating projected assignment right-hand side"
                                        ),
                                    ));
                                }
                                if self.checker.types.contains_iface_view(place.ty) {
                                    self.store_value(path_opt, &coerced)?;
                                }
                                Ok(vec![TypedStmt::Assign {
                                    target: place,
                                    value: coerced,
                                }])
                            } else {
                                if !is_global
                                    && self.locals[id.0].is_param
                                    && self.locals[id.0].name == "self"
                                    && self.locals[id.0].ty.is_composite()
                                {
                                    return Err(CompileError::new(
                                        *span,
                                        "cannot reassign composite method receiver `self`; mutate its `var` fields instead",
                                    ));
                                }
                                if !is_fully_var && (is_global || self.init.may.contains(&id)) {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "cannot reassign immutable `val` variable '{label_name}'"
                                        ),
                                    ));
                                }
                                let e = self.check_expr_consume(value, Some(place.ty))?;
                                let coerced = self.coerce_to(e, place.ty, *span)?;
                                if self.reachable {
                                    if !is_fully_var && self.init.may.contains(&id) {
                                        return Err(CompileError::new(
                                            *span,
                                            format!(
                                                "cannot reassign immutable `val` variable '{label_name}'"
                                            ),
                                        ));
                                    }
                                    self.init.mark_init(id);
                                    self.move_spans.remove(&id);
                                }
                                Ok(vec![TypedStmt::Assign {
                                    target: place,
                                    value: coerced,
                                }])
                            }
                        }
                    }
                } else {
                    if let TypedPlaceRoot::Var { id, is_global } = &place.root
                        && !has_projection
                        && !*is_global
                        && self.locals[id.0].is_param
                        && self.locals[id.0].name == "self"
                        && self.locals[id.0].ty.is_composite()
                    {
                        return Err(CompileError::new(
                            *span,
                            "cannot reassign composite method receiver `self`; mutate its `var` fields instead",
                        ));
                    }
                    let allowed = if has_projection {
                        can_mutate_interior
                    } else {
                        is_fully_var
                    };
                    if !allowed {
                        return Err(CompileError::new(
                            *span,
                            format!("cannot compound-assign immutable `val` '{label_name}'"),
                        ));
                    }
                    if let TypedPlaceRoot::Var { id, is_global } = &place.root {
                        if let Some(ref tp) = path_opt {
                            self.check_exclusive_borrow(tp, *span, "mutate")?;
                        }
                        if !*is_global && !self.init.must_live.contains(id) {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "variable '{label_name}' may be uninitialized or moved before read"
                                ),
                            ));
                        }
                    }
                    let bin_op = match op {
                        AssignOp::AddAssign => BinaryOp::Add,
                        AssignOp::SubAssign => BinaryOp::Sub,
                        AssignOp::MulAssign => BinaryOp::Mul,
                        AssignOp::DivAssign => BinaryOp::Div,
                        AssignOp::ModAssign => BinaryOp::Mod,
                        AssignOp::Assign => unreachable!(),
                    };
                    let valid_compound = if let Type::Vec(vid) = place.ty {
                        let elem = self.checker.types.vecs[vid.0].elem;
                        elem.is_numeric() && !(bin_op == BinaryOp::Mod && elem.is_float())
                    } else {
                        place.ty.is_numeric() && !(bin_op == BinaryOp::Mod && place.ty.is_float())
                    };
                    if !valid_compound {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "invalid compound assignment on type '{}'",
                                self.checker.types.type_name(place.ty)
                            ),
                        ));
                    }
                    let rhs = self.with_borrow_guard(
                        list_guard_path,
                        false,
                        "list element assignment target",
                        *span,
                        |this| this.check_expr(value, Some(place.ty)),
                    )?;
                    if let TypedPlaceRoot::Var { id, is_global } = &place.root
                        && self.reachable
                        && !*is_global
                        && !self.init.must_live.contains(id)
                    {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "variable '{label_name}' was moved while evaluating compound assignment right-hand side"
                            ),
                        ));
                    }
                    let rhs_coerced = self.coerce_to(rhs, place.ty, *span)?;
                    Ok(vec![TypedStmt::CompoundAssign {
                        target: place,
                        op: bin_op,
                        value: rhs_coerced,
                    }])
                }
            }
            _ => unreachable!("non-assign/binding stmt"),
        }
    }
}
