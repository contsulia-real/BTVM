//! Submodule extracted from check.rs.

use super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(super) fn check_block(&mut self, block: &Block) -> Result<TypedBlock, CompileError> {
        self.local_scopes.push(HashMap::new());
        self.func_scopes.push(HashMap::new());
        self.block_owned_stack.push(Vec::new());
        let mut stmts = Vec::new();

        for stmt in &block.stmts {
            if let Stmt::LocalFunc(decl) = stmt {
                if self.in_global_init {
                    return Err(CompileError::new(
                        decl.span,
                        "local functions are not allowed in global initializers",
                    ));
                }
                if !decl.generics.is_empty() {
                    return Err(CompileError::new(
                        decl.span,
                        "generic local functions inside function bodies are not supported",
                    ));
                }
                if decl.receiver.is_some() || decl.self_param.is_some() {
                    return Err(CompileError::new(
                        decl.span,
                        "local functions cannot have receivers or `self` parameter",
                    ));
                }
                if self.name_in_current_scope(&decl.name) {
                    return Err(CompileError::new(
                        decl.span,
                        format!("duplicate local symbol '{}'", decl.name),
                    ));
                }
                let mut params = Vec::new();
                for p in &decl.params {
                    if p.name == "self" {
                        return Err(CompileError::new(
                            p.span,
                            "local functions cannot have `self` parameter",
                        ));
                    }
                    let ty = resolve_type(
                        &p.ty,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.checker,
                        &self.subst,
                        true,
                        self.mono_depth,
                    )?;
                    params.push((
                        p.mode,
                        p.name.clone(),
                        param_type(&mut self.checker.types, p, ty),
                    ));
                }
                let ret_ty = resolve_type(
                    &decl.return_type,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
                )?;
                let cache_key = (decl.span.start, decl.span.end);
                let fid = if let Some(&existing) = self.local_func_cache.get(&cache_key) {
                    existing
                } else {
                    let id = FuncId(self.checker.funcs.len());
                    self.checker.funcs.push(None);
                    self.local_func_cache.insert(cache_key, id);
                    id
                };
                let symbol = format!("{}__{}__{}", self.symbol_prefix, decl.name, fid.0);
                let sig = FuncSig {
                    id: fid,
                    owner_mod: self.scope.mod_id,
                    is_pub: false,
                    symbol,
                    is_variadic: decl.params.last().is_some_and(|p| p.is_variadic),
                    params,
                    return_type: ret_ty,
                };
                self.func_scopes
                    .last_mut()
                    .unwrap()
                    .insert(decl.name.clone(), sig);
            }
        }

        for stmt in &block.stmts {
            if let Stmt::LocalFunc(decl) = stmt {
                let sig = self
                    .func_scopes
                    .last()
                    .unwrap()
                    .get(&decl.name)
                    .unwrap()
                    .clone();
                let mut nested = FnChecker {
                    init: InitState::with_globals(self.checker.global_borrows.clone()),
                    checker: self.checker,
                    scope: self.scope,
                    all_scopes: self.all_scopes,
                    local_scopes: vec![HashMap::new()],
                    func_scopes: self.func_scopes.clone(),
                    block_owned_stack: Vec::new(),
                    locals: Vec::new(),
                    return_type: sig.return_type,
                    loop_stack: Vec::new(),
                    reachable: true,
                    in_global_init: false,
                    in_unsafe: false,
                    active_borrows: Vec::new(),
                    expr_borrows: Box::default(),
                    symbol_prefix: sig.symbol.clone(),
                    subst: self.subst.clone(),
                    mono_depth: self.mono_depth,
                    local_func_cache: HashMap::new(),
                    var_decl_spans: HashMap::new(),
                    move_spans: HashMap::new(),
                };
                let mut param_ids = Vec::new();
                for (pmode, pname, pty) in &sig.params {
                    if *pty == Type::Unit {
                        return Err(CompileError::new(
                            decl.span,
                            "parameters cannot have type `unit`",
                        ));
                    }
                    if nested.local_scopes[0].contains_key(pname) {
                        return Err(CompileError::new(
                            decl.span,
                            format!("duplicate parameter '{pname}'"),
                        ));
                    }
                    let pid = VarId(nested.locals.len());
                    let is_var = *pmode == ParamMode::Var;
                    let is_move_param = *pmode == ParamMode::Move;
                    nested.locals.push(TypedVar {
                        id: pid,
                        name: pname.clone(),
                        ty: *pty,
                        is_var,
                        is_param: true,
                        is_move_param,
                        is_borrowed_ptr: false,
                    });
                    nested.var_decl_spans.insert(pid, decl.span);
                    nested.local_scopes[0].insert(
                        pname.clone(),
                        VarEntry {
                            id: pid,
                            ty: *pty,
                            is_var,
                            is_global: false,
                            is_move_param,
                            decl_span: decl.span,
                        },
                    );
                    nested.register_param_borrows(pid, *pty);
                    nested.init.mark_init(pid);
                    param_ids.push(pid);
                }
                let body = nested.check_block(&decl.body)?;
                let always_ret = !nested.reachable;
                if sig.return_type != Type::Unit && !always_ret {
                    return Err(CompileError::new(
                        decl.span,
                        format!(
                            "local function '{}' must explicitly `return` on all paths",
                            decl.name
                        ),
                    ));
                }
                nested.finish_var_param_clears(sig.id);
                nested.finish_global_returns(sig.id);
                self.checker.funcs[sig.id.0] = Some(TypedFunc {
                    id: sig.id,
                    symbol: sig.symbol,
                    params: param_ids,
                    return_type: sig.return_type,
                    locals: nested.locals,
                    body,
                    span: decl.span,
                    source_file: self
                        .checker
                        .module_sources
                        .get(self.scope.mod_id)
                        .map(|(p, _)| p.clone()),
                });
            }
        }

        for stmt in &block.stmts {
            if matches!(stmt, Stmt::LocalFunc(_)) {
                continue;
            }
            let checked = match self.check_stmt(stmt) {
                Ok(c) => c,
                Err(e) => {
                    self.block_owned_stack.pop();
                    self.func_scopes.pop();
                    self.pop_borrow_scope();
                    return Err(e);
                }
            };
            stmts.extend(checked);
        }

        let owned_locals = self.block_owned_stack.pop().unwrap_or_default();
        self.func_scopes.pop();
        self.pop_borrow_scope();
        Ok(TypedBlock {
            owned_locals,
            stmts,
        })
    }

    pub(super) fn type_has_interior_mut(ty: Type) -> bool {
        matches!(ty, Type::Struct(_) | Type::List(_) | Type::Vec(_))
    }

    pub(super) fn root_allows_interior_mut(&self, id: VarId, is_global: bool) -> bool {
        if is_global {
            let g = &self.checker.globals[id.0];
            g.is_var || Self::type_has_interior_mut(g.ty)
        } else {
            let local = &self.locals[id.0];
            local.is_var
                || ((!local.is_param || local.is_move_param)
                    && Self::type_has_interior_mut(local.ty))
        }
    }

    pub(super) fn resolve_assign_place(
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

    #[inline(never)]
    pub(super) fn type_check_stmt(&mut self, stmt: &Stmt) -> Result<Vec<TypedStmt>, CompileError> {
        if self.in_global_init {
            return Err(CompileError::new(
                stmt_span(stmt),
                "statements are not allowed inside global initializers",
            ));
        }
        match stmt {
            Stmt::LocalFunc(_) => Ok(Vec::new()),
            Stmt::Unsafe { body, .. } => {
                let prev = self.in_unsafe;
                self.in_unsafe = true;
                let res = self.check_block(body);
                self.in_unsafe = prev;
                Ok(vec![TypedStmt::Unsafe(res?)])
            }
            Stmt::Asm(asm_block) => {
                if !self.in_unsafe {
                    return Err(CompileError::new(
                        asm_block.span,
                        "`asm` blocks are only allowed inside `unsafe { ... }`",
                    ));
                }
                let parts = self.check_asm_block(asm_block)?;
                Ok(vec![TypedStmt::Asm { parts }])
            }
            Stmt::Binding(bind) => {
                if self.name_in_current_scope(&bind.name) {
                    let mut err = CompileError::new(
                        bind.span,
                        format!("duplicate declaration '{}'", bind.name),
                    );
                    if let Some(prev) = self.local_scopes.last().and_then(|s| s.get(&bind.name)) {
                        if prev.decl_span.line > 0 {
                            err = err.with_note(
                                prev.decl_span,
                                format!("previous declaration of '{}' here", bind.name),
                            );
                        }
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
                                    return Err(CompileError::new(*span, format!("variable '{label_name}' was moved while evaluating projected assignment right-hand side")));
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
                    if let TypedPlaceRoot::Var { id, is_global } = &place.root {
                        if !has_projection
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
                                format!("variable '{label_name}' may be uninitialized or moved before read"),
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
                    if let TypedPlaceRoot::Var { id, is_global } = &place.root {
                        if self.reachable && !*is_global && !self.init.must_live.contains(id) {
                            return Err(CompileError::new(*span, format!("variable '{label_name}' was moved while evaluating compound assignment right-hand side")));
                        }
                    }
                    let rhs_coerced = self.coerce_to(rhs, place.ty, *span)?;
                    Ok(vec![TypedStmt::CompoundAssign {
                        target: place,
                        op: bin_op,
                        value: rhs_coerced,
                    }])
                }
            }
            Stmt::If {
                cond,
                then_block,
                else_branch,
                span,
            } => {
                let c = self.check_expr(cond, Some(Type::Bool))?;
                if c.ty != Type::Bool {
                    return Err(CompileError::new(
                        *span,
                        format!(
                            "`if` condition must be `bool`, found `{}`",
                            self.checker.types.type_name(c.ty)
                        ),
                    ));
                }
                let after_cond_init = self.init.clone();
                let after_cond_reach = self.reachable;
                let tb = self.check_block(then_block)?;
                let then_init = self.init.clone();
                let then_reach = self.reachable;

                self.init = after_cond_init.clone();
                self.reachable = after_cond_reach;
                let (eb_opt, else_init, else_reach) = match else_branch {
                    Some(ElseBranch::Block(b)) => {
                        let eb = self.check_block(b)?;
                        (Some(eb), self.init.clone(), self.reachable)
                    }
                    Some(ElseBranch::ElseIf(elif)) => {
                        let es = self.check_stmt(elif)?;
                        (
                            Some(TypedBlock {
                                owned_locals: Vec::new(),
                                stmts: es,
                            }),
                            self.init.clone(),
                            self.reachable,
                        )
                    }
                    None => (None, after_cond_init, after_cond_reach),
                };
                match (then_reach, else_reach) {
                    (true, true) => {
                        self.init = then_init.intersect(&else_init);
                        self.reachable = true;
                    }
                    (true, false) => {
                        self.init = then_init;
                        self.reachable = true;
                    }
                    (false, true) => {
                        self.init = else_init;
                        self.reachable = true;
                    }
                    (false, false) => {
                        self.init = then_init.intersect(&else_init);
                        self.reachable = false;
                    }
                }
                Ok(vec![TypedStmt::If {
                    cond: c,
                    then_block: tb,
                    else_block: eb_opt,
                }])
            }
            Stmt::For {
                is_var,
                var_name,
                iter,
                body,
                span,
            } => {
                let iter_typed = self.check_expr(iter, None)?;
                let elem_ty = match iter_typed.ty {
                    Type::Vec(vid) => self.checker.types.vecs[vid.0].elem,
                    Type::List(lid) => self.checker.types.lists[lid.0].elem,
                    Type::Slice(id) => {
                        if *is_var {
                            return Err(CompileError::new(
                                *span,
                                "variadic slices are read-only; cannot iterate with `for var`",
                            ));
                        }
                        self.checker.types.slice_def(id).readonly_elem()
                    }
                    _ => {
                        return Err(CompileError::new(
                            iter.span,
                            format!(
                                "`for` expects a `vec<T, N>` or `list<T>`, found `{}`",
                                self.checker.types.type_name(iter_typed.ty)
                            ),
                        ));
                    }
                };
                if *is_var {
                    self.validate_mutable_lvalue_from_typed(&iter_typed)?;
                }
                let lock_path = self.extract_path_from_typed_expr(&iter_typed);
                if let Some(ref p) = lock_path {
                    if *is_var {
                        self.check_exclusive_borrow(p, *span, "mutably iterate over")?;
                    } else {
                        self.check_shared_borrow(p, *span)?;
                    }
                }
                if self.name_in_current_scope(var_name) {
                    return Err(CompileError::new(
                        *span,
                        format!("duplicate loop variable '{var_name}'"),
                    ));
                }

                let var_id = VarId(self.locals.len());
                self.locals.push(TypedVar {
                    id: var_id,
                    name: var_name.clone(),
                    ty: elem_ty,
                    is_var: *is_var,
                    is_param: true,
                    is_move_param: false,
                    is_borrowed_ptr: true,
                });

                self.expr_borrows
                    .var_scope_depth
                    .insert(var_id, self.local_scopes.len() + 1);
                self.var_decl_spans.insert(var_id, *span);
                let mut entry_init = self.init.clone();
                let entry_reach = self.reachable;
                let saved_locals = self.locals.len();
                entry_init.retain_below(saved_locals);
                if self.checker.types.contains_iface_view(elem_ty) {
                    let origins = self.expr_origins(&iter_typed);
                    Rc::make_mut(&mut entry_init.borrows)
                        .var_borrows
                        .insert((var_id, false).into(), origins);
                }
                let mut header_init = entry_init.clone();
                header_init.mark_init(var_id);

                let mut typed_body = None;
                let mut final_breaks = Vec::new();
                if *is_var {
                    if let Some(path) = &lock_path {
                        self.expr_borrows.iter_sources.insert(var_id, path.root);
                    }
                }
                self.with_borrow_guard(lock_path, *is_var, "for loop", *span, |this| {
                    this.local_scopes.push(HashMap::new());
                    this.local_scopes.last_mut().unwrap().insert(
                        var_name.clone(),
                        VarEntry {
                            id: var_id,
                            ty: elem_ty,
                            is_var: *is_var,
                            is_global: false,
                            is_move_param: false,
                            decl_span: *span,
                        },
                    );

                    let res: Result<(), CompileError> = (|| loop {
                        this.locals.truncate(saved_locals);
                        this.init = header_init.clone();
                        this.reachable = entry_reach;

                        this.loop_stack.push(LoopFlow::default());
                        let tb = this.check_block(body)?;
                        let mut flow = this.loop_stack.pop().unwrap();

                        let mut back_edges = std::mem::take(&mut flow.continue_inits);
                        if this.reachable {
                            back_edges.push(this.init.clone());
                        }
                        for st in &mut back_edges {
                            st.retain_below(saved_locals);
                        }

                        if !back_edges.is_empty() {
                            let mut all = Vec::with_capacity(1 + back_edges.len());
                            all.push(entry_init.clone());
                            all.extend(back_edges);
                            let mut next_header = InitState::join_all(&all);
                            next_header.mark_init(var_id);
                            if next_header != header_init {
                                header_init = next_header;
                                continue;
                            }
                        }

                        typed_body = Some(tb);
                        final_breaks = flow.break_inits;
                        break Ok(());
                    })();

                    this.pop_borrow_scope();
                    res
                })?;
                self.expr_borrows.iter_sources.remove(&var_id);

                let mut exit_states = Vec::new();
                if entry_reach {
                    let mut s = header_init;
                    s.retain_below(saved_locals - 1);
                    exit_states.push(s);
                }
                for mut brk in final_breaks {
                    brk.retain_below(saved_locals - 1);
                    exit_states.push(brk);
                }
                if exit_states.is_empty() {
                    self.reachable = false;
                } else {
                    self.init = InitState::join_all(&exit_states);
                    self.reachable = true;
                }
                Ok(vec![TypedStmt::For {
                    var_id,
                    is_var: *is_var,
                    iter: iter_typed,
                    body: typed_body.expect("loop body"),
                }])
            }
            Stmt::While { cond, body, span } => {
                let mut entry_init = self.init.clone();
                let entry_reach = self.reachable;
                let saved_locals = self.locals.len();
                entry_init.retain_below(saved_locals);
                let mut header_init = entry_init.clone();

                loop {
                    self.locals.truncate(saved_locals);
                    self.init = header_init.clone();
                    self.reachable = entry_reach;

                    let c = self.check_expr(cond, Some(Type::Bool))?;
                    if c.ty != Type::Bool {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "`while` condition must be `bool`, found `{}`",
                                self.checker.types.type_name(c.ty)
                            ),
                        ));
                    }
                    let after_cond_init = self.init.clone();
                    let after_cond_reach = self.reachable;

                    self.loop_stack.push(LoopFlow::default());
                    let tb = self.check_block(body)?;
                    let mut flow = self.loop_stack.pop().unwrap();

                    let mut back_edges = std::mem::take(&mut flow.continue_inits);
                    if self.reachable {
                        back_edges.push(self.init.clone());
                    }
                    for st in &mut back_edges {
                        st.retain_below(saved_locals);
                    }

                    if !back_edges.is_empty() {
                        let mut all = Vec::with_capacity(1 + back_edges.len());
                        all.push(entry_init.clone());
                        all.extend(back_edges);
                        let next_header = InitState::join_all(&all);
                        if next_header != header_init {
                            header_init = next_header;
                            continue;
                        }
                    }

                    let mut exit_states = Vec::new();
                    if after_cond_reach {
                        let mut s = after_cond_init;
                        s.retain_below(saved_locals);
                        exit_states.push(s);
                    }
                    for mut brk in flow.break_inits {
                        brk.retain_below(saved_locals);
                        exit_states.push(brk);
                    }
                    if exit_states.is_empty() {
                        self.reachable = false;
                    } else {
                        self.init = InitState::join_all(&exit_states);
                        self.reachable = true;
                    }
                    return Ok(vec![TypedStmt::While { cond: c, body: tb }]);
                }
            }
            Stmt::Loop { body, .. } => {
                let mut entry_init = self.init.clone();
                let entry_reach = self.reachable;
                let saved_locals = self.locals.len();
                entry_init.retain_below(saved_locals);
                let mut header_init = entry_init.clone();

                loop {
                    self.locals.truncate(saved_locals);
                    self.init = header_init.clone();
                    self.reachable = entry_reach;

                    self.loop_stack.push(LoopFlow::default());
                    let tb = self.check_block(body)?;
                    let mut flow = self.loop_stack.pop().unwrap();

                    let mut back_edges = std::mem::take(&mut flow.continue_inits);
                    if self.reachable {
                        back_edges.push(self.init.clone());
                    }
                    for st in &mut back_edges {
                        st.retain_below(saved_locals);
                    }

                    if !back_edges.is_empty() {
                        let mut all = Vec::with_capacity(1 + back_edges.len());
                        all.push(entry_init.clone());
                        all.extend(back_edges);
                        let next_header = InitState::join_all(&all);
                        if next_header != header_init {
                            header_init = next_header;
                            continue;
                        }
                    }

                    if flow.break_inits.is_empty() {
                        self.reachable = false;
                    } else {
                        let mut exits = flow.break_inits;
                        for s in &mut exits {
                            s.retain_below(saved_locals);
                        }
                        self.init = InitState::join_all(&exits);
                        self.reachable = entry_reach;
                    }
                    return Ok(vec![TypedStmt::Loop { body: tb }]);
                }
            }
            Stmt::Break(span) => {
                if self.loop_stack.is_empty() {
                    return Err(CompileError::new(*span, "`break` outside of loop"));
                }
                if self.reachable {
                    let init = self.init.clone();
                    self.loop_stack.last_mut().unwrap().break_inits.push(init);
                }
                self.reachable = false;
                Ok(vec![TypedStmt::Break])
            }
            Stmt::Continue(span) => {
                if self.loop_stack.is_empty() {
                    return Err(CompileError::new(*span, "`continue` outside of loop"));
                }
                if self.reachable {
                    let init = self.init.clone();
                    self.loop_stack
                        .last_mut()
                        .unwrap()
                        .continue_inits
                        .push(init);
                }
                self.reachable = false;
                Ok(vec![TypedStmt::Continue])
            }
            Stmt::Return { value, span } => {
                let ret_val = match (self.return_type, value) {
                    (Type::Unit, None) => None,
                    (Type::Unit, Some(_)) => {
                        return Err(CompileError::new(
                            *span,
                            "`unit` function cannot return a value",
                        ));
                    }
                    (ty, Some(e)) => {
                        // §5.1: `return a` on a local owned var or `move` param implicitly moves out.
                        let checked = if let ExprKind::Ident(name) = &e.kind {
                            if let Some(entry) = self.lookup_local_only(name).cloned() {
                                if self.checker.types.is_move(entry.ty) {
                                    if self.locals[entry.id.0].is_param && !entry.is_move_param {
                                        return Err(CompileError::new(
                                            e.span,
                                            format!(
                                                "cannot return borrowed parameter '{name}' of non-Copy type `{}`",
                                                self.checker.types.type_name(entry.ty)
                                            ),
                                        ));
                                    }
                                    if !self.init.must.contains(&entry.id) {
                                        return Err(CompileError::new(
                                            e.span,
                                            format!(
                                                "variable '{name}' used before definite initialization"
                                            ),
                                        ));
                                    }
                                    if !self.init.must_live.contains(&entry.id) {
                                        return Err(self.attach_move_note(
                                            CompileError::new(
                                                e.span,
                                                format!("use of moved variable '{name}'"),
                                            ),
                                            entry.id,
                                            name,
                                        ));
                                    }
                                    let path = PlacePath {
                                        root: (entry.id, false),
                                        steps: Vec::new(),
                                    };
                                    self.check_exclusive_borrow(&path, e.span, "move")?;
                                    if self.reachable {
                                        self.init.mark_moved(entry.id);
                                        self.move_spans.insert(entry.id, e.span);
                                    }
                                    TypedExpr {
                                        kind: TypedExprKind::Move { id: entry.id },
                                        ty: entry.ty,
                                        span: e.span,
                                    }
                                } else {
                                    self.check_expr_consume(e, Some(ty))?
                                }
                            } else {
                                self.check_expr_consume(e, Some(ty))?
                            }
                        } else {
                            self.check_expr_consume(e, Some(ty))?
                        };
                        Some(self.coerce_to(checked, ty, e.span)?)
                    }
                    (ty, None) => {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "expected return value of type `{}`",
                                self.checker.types.type_name(ty)
                            ),
                        ));
                    }
                };
                self.reachable = false;
                Ok(vec![TypedStmt::Return { value: ret_val }])
            }
            Stmt::Match(m) => {
                let (scrutinee, consumes_scrutinee, arms, _) = self.check_match(m, false, None)?;
                Ok(vec![TypedStmt::Match {
                    scrutinee,
                    consumes_scrutinee,
                    arms,
                }])
            }
            Stmt::Expr { expr, .. } => {
                let e = self.check_expr(expr, None)?;
                Ok(vec![TypedStmt::Expr(e)])
            }
        }
    }

    pub(super) fn check_asm_block(
        &mut self,
        asm_block: &AsmBlock,
    ) -> Result<Vec<TypedAsmPart>, CompileError> {
        let raw = &asm_block.raw;
        let bytes = raw.as_bytes();
        let mut parts = Vec::new();
        let mut raw_start = 0usize;
        let mut i = 0usize;

        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else if bytes[i] == b'\n' {
                        break;
                    } else {
                        i += 1;
                    }
                }
            } else if b == b';' || (b == b'/' && bytes.get(i + 1) == Some(&b'/')) {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else if b == b'[' {
                let bracket_start = i;
                let double_deref = bytes.get(i + 1) == Some(&b'[');
                let inner_start = i + if double_deref { 2 } else { 1 };
                let mut scan = inner_start;
                let mut found_end = None;
                while scan < bytes.len() {
                    if bytes[scan] == b']' {
                        if double_deref {
                            if bytes.get(scan + 1) == Some(&b']') {
                                found_end = Some((scan, scan + 2));
                                break;
                            }
                            return Err(CompileError::new(
                                asm_block.span,
                                "mismatched ']' in `[[...]]` asm operand",
                            ));
                        } else {
                            found_end = Some((scan, scan + 1));
                            break;
                        }
                    } else if bytes[scan] == b'\n' || bytes[scan] == b'[' {
                        return Err(CompileError::new(
                            asm_block.span,
                            "malformed `[...]` operand in `asm` block",
                        ));
                    }
                    scan += 1;
                }
                let Some((inner_end, bracket_end)) = found_end else {
                    return Err(CompileError::new(
                        asm_block.span,
                        "unclosed `[` operand in `asm` block",
                    ));
                };
                let inner = raw[inner_start..inner_end].trim();
                if let Some(slot_part) =
                    self.try_resolve_asm_slot(inner, double_deref, asm_block.span)?
                {
                    if bracket_start > raw_start {
                        parts.push(TypedAsmPart::Raw(raw[raw_start..bracket_start].to_string()));
                    }
                    parts.push(slot_part);
                    raw_start = bracket_end;
                }
                i = bracket_end;
            } else {
                i += 1;
            }
        }
        if raw_start < raw.len() {
            parts.push(TypedAsmPart::Raw(raw[raw_start..].to_string()));
        }
        Ok(parts)
    }

    pub(super) fn try_resolve_asm_slot(
        &self,
        inner: &str,
        double_deref: bool,
        span: Span,
    ) -> Result<Option<TypedAsmPart>, CompileError> {
        if inner.is_empty() {
            return Err(CompileError::new(span, "empty `[]` operand in `asm` block"));
        }
        // Raw TASM register/address forms (`[FP+off]`, `[PC-off]`, `[0]`, `[__sys_blk]`, `[__ro_f_0]`, etc.).
        if inner.starts_with("__")
            || inner == "FP"
            || inner == "PC"
            || inner.starts_with("FP+")
            || inner.starts_with("FP-")
            || inner.starts_with("PC+")
            || inner.starts_with("PC-")
            || inner.starts_with("fp9(")
            || inner.starts_with("fp27(")
            || inner.starts_with("abs9(")
            || inner.starts_with("abs27(")
            || inner.starts_with("rel9(")
            || inner.starts_with("rel27(")
            || inner.starts_with("rel(")
            || inner.starts_with(|c: char| c.is_ascii_digit() || c == '-')
        {
            return Ok(None);
        }

        // Parse `<ident> ('.' <ident>)* (('+' | '-') <int>)?`
        let (path_str, extra_off) = if let Some(pos) = inner.find(['+', '-']) {
            let sign = if inner.as_bytes()[pos] == b'-' {
                -1i64
            } else {
                1i64
            };
            let off_str = inner[pos + 1..].trim();
            let mag = off_str.parse::<i64>().map_err(|_| {
                CompileError::new(
                    span,
                    format!("invalid offset expression in `asm` operand `[{inner}]`"),
                )
            })?;
            (inner[..pos].trim(), sign * mag)
        } else {
            (inner, 0)
        };

        let mut segs = path_str.split('.').map(str::trim);
        let Some(base_name) = segs.next() else {
            return Err(CompileError::new(
                span,
                format!("invalid `asm` operand `[{inner}]`"),
            ));
        };
        let (root, is_global, mut cur_ty, is_indirect_param) =
            if let Some(entry) = self.lookup_local_only(base_name) {
                if !self.init.must_live.contains(&entry.id) {
                    return Err(CompileError::new(
                        span,
                        format!("variable '{base_name}' in `asm` may be uninitialized or moved"),
                    ));
                }
                let loc = &self.locals[entry.id.0];
                let ind = loc.is_param && (loc.is_var || loc.ty.is_composite());
                (entry.id, false, entry.ty, ind)
            } else if let Some(entry) = self.lookup_global(base_name, span)? {
                (entry.id, true, entry.ty, false)
            } else {
                return Err(CompileError::new(
                    span,
                    format!("unknown variable '{base_name}' in `asm` operand"),
                ));
            };

        let mut field_offset = 0i64;
        for fname in segs {
            let Type::Struct(sid) = cur_ty else {
                return Err(CompileError::new(
                    span,
                    format!(
                        "cannot access field '{fname}' on non-struct `{}` in `asm`",
                        self.checker.types.type_name(cur_ty)
                    ),
                ));
            };
            let sdef = &self.checker.types.structs[sid.0];
            let Some(fdef) = sdef.fields.iter().find(|f| f.name == fname) else {
                return Err(CompileError::new(
                    span,
                    format!("struct `{}` has no field '{fname}'", sdef.name),
                ));
            };
            if sdef.owner_mod != self.scope.mod_id && !fdef.is_pub {
                return Err(CompileError::new(
                    span,
                    format!("field '{fname}' of struct `{}` is private", sdef.name),
                ));
            }
            field_offset += i64::from(fdef.offset_trits);
            cur_ty = fdef.ty;
        }

        if double_deref && is_indirect_param && (field_offset + extra_off != 0) {
            return Err(CompileError::new(
                span,
                "cannot double-dereference `[arg.field]` with non-zero offset in `asm`; copy pointer to a local first",
            ));
        }

        if is_global {
            self.record_global_access(&(root, true).into(), true, span);
        }
        Ok(Some(TypedAsmPart::Slot {
            root,
            is_global,
            field_offset,
            double_deref,
            extra_trit_offset: extra_off,
        }))
    }

    pub(super) fn alloc_local(&mut self, bind: &BindingStmt, ty: Type) -> VarId {
        let id = VarId(self.locals.len());
        let is_var = bind.mutability == Mutability::Var;
        self.expr_borrows
            .var_scope_depth
            .insert(id, self.local_scopes.len());
        self.var_decl_spans.insert(id, bind.span);
        self.locals.push(TypedVar {
            id,
            name: bind.name.clone(),
            ty,
            is_var,
            is_param: false,
            is_move_param: false,
            is_borrowed_ptr: false,
        });
        self.local_scopes.last_mut().unwrap().insert(
            bind.name.clone(),
            VarEntry {
                id,
                ty,
                is_var,
                is_global: false,
                is_move_param: false,
                decl_span: bind.span,
            },
        );
        if self.checker.types.needs_drop(ty) {
            if let Some(scope_vec) = self.block_owned_stack.last_mut() {
                scope_vec.push(id);
            }
        }
        id
    }

    pub(super) fn alloc_pattern_binding(
        &mut self,
        name: &str,
        ty: Type,
        span: Span,
    ) -> Result<VarId, CompileError> {
        if self.name_in_current_scope(name) {
            let mut err = CompileError::new(span, format!("duplicate pattern binding '{name}'"));
            if let Some(prev) = self.local_scopes.last().and_then(|s| s.get(name)) {
                if prev.decl_span.line > 0 {
                    err = err.with_note(
                        prev.decl_span,
                        format!("previous declaration of '{name}' here"),
                    );
                }
            }
            return Err(err);
        }
        let id = VarId(self.locals.len());
        self.expr_borrows
            .var_scope_depth
            .insert(id, self.local_scopes.len());
        self.var_decl_spans.insert(id, span);
        self.locals.push(TypedVar {
            id,
            name: name.to_string(),
            ty,
            is_var: false,
            is_param: false,
            is_move_param: false,
            is_borrowed_ptr: false,
        });
        self.local_scopes.last_mut().unwrap().insert(
            name.to_string(),
            VarEntry {
                id,
                ty,
                is_var: false,
                is_global: false,
                is_move_param: false,
                decl_span: span,
            },
        );
        self.init.mark_init(id);
        Ok(id)
    }

    pub(super) fn check_match(
        &mut self,
        m: &MatchNode,
        as_expr: bool,
        hint: Option<Type>,
    ) -> Result<(TypedExpr, bool, Vec<TypedMatchArm>, Option<Type>), CompileError> {
        let scr_is_move = matches!(unwrap_parens(&m.scrutinee).kind, ExprKind::Move(_));
        let scr = if scr_is_move {
            self.check_expr_consume(&m.scrutinee, None)?
        } else {
            self.check_expr(&m.scrutinee, None)?
        };
        if scr.ty == Type::Unit {
            return Err(CompileError::new(
                m.scrutinee.span,
                "cannot `match` on `unit` expression",
            ));
        }
        let consumes_scrutinee = !matches!(
            scr.kind,
            TypedExprKind::Var { .. }
                | TypedExprKind::FieldAccess { .. }
                | TypedExprKind::Index { .. }
                | TypedExprKind::Deref { .. }
        );

        let mut seen_trit = [false; 3];
        let mut seen_bool = [false; 2];
        let mut seen_ints: HashSet<i64> = HashSet::new();
        let mut seen_variants: Vec<bool> = match scr.ty {
            Type::Enum(eid) => vec![false; self.checker.types.enums[eid.0].variants.len()],
            _ => Vec::new(),
        };
        let mut saw_wildcard = false;
        let mut has_non_exhaustive_pat = false;

        let after_scr_init = self.init.clone();
        let after_scr_reach = self.reachable;
        let mut reachable_inits: Vec<InitState> = Vec::new();
        let mut result_ty: Option<Type> = None;
        let mut typed_arms = Vec::with_capacity(m.arms.len());

        for arm in &m.arms {
            if saw_wildcard {
                return Err(CompileError::new(
                    arm.span,
                    "unreachable match arm after `_` wildcard",
                ));
            }
            self.init = after_scr_init.clone();
            self.reachable = after_scr_reach;

            self.local_scopes.push(HashMap::new());
            self.func_scopes.push(HashMap::new());
            let mut pat_owned_locals: Vec<VarId> = Vec::new();

            let normalized;
            let pattern = match &arm.pattern {
                Pattern::Name { name, span }
                    if matches!(name.as_str(), "Ok" | "Err")
                        && matches!(scr.ty,Type::Enum(id) if self.checker.types.result_types(id).is_some()) =>
                {
                    normalized = Pattern::Path {
                        path: vec![name.clone()],
                        generics: Vec::new(),
                        bindings: vec![],
                        has_parens: false,
                        span: *span,
                    };
                    &normalized
                }
                p => p,
            };
            let pat_res: Result<TypedPattern, CompileError> = (|| match pattern {
                Pattern::Wildcard(_) => {
                    saw_wildcard = true;
                    Ok(TypedPattern::Wildcard)
                }
                Pattern::BoolLit { value, span } => {
                    if scr.ty != Type::Bool {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "bool pattern incompatible with scrutinee type `{}`",
                                self.checker.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    let idx = usize::from(*value);
                    if seen_bool[idx] {
                        return Err(CompileError::new(*span, "duplicate bool match arm"));
                    }
                    seen_bool[idx] = true;
                    Ok(TypedPattern::Bool(*value))
                }
                Pattern::TritLit {
                    raw,
                    single_trit,
                    span,
                } => {
                    if *single_trit && scr.ty == Type::Trit {
                        let val = match raw.as_str() {
                            "-" => -1,
                            "0" => 0,
                            "+" => 1,
                            _ => unreachable!(),
                        };
                        let idx = (val + 1) as usize;
                        if seen_trit[idx] {
                            return Err(CompileError::new(*span, "duplicate trit match arm"));
                        }
                        seen_trit[idx] = true;
                        Ok(TypedPattern::Trit(val))
                    } else if scr.ty.is_int() {
                        let val = parse_bt_digits(raw).ok_or_else(|| {
                            CompileError::new(*span, "balanced ternary literal out of range")
                        })?;
                        let (lo, hi) = scr.ty.int_bounds().unwrap();
                        if !(lo..=hi).contains(&val) {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "pattern `0t{raw}` out of range for `{}`",
                                    self.checker.types.type_name(scr.ty)
                                ),
                            ));
                        }
                        let v = val as i64;
                        if !seen_ints.insert(v) {
                            return Err(CompileError::new(
                                *span,
                                "duplicate integer match pattern",
                            ));
                        }
                        Ok(TypedPattern::Int(v))
                    } else {
                        Err(CompileError::new(
                            *span,
                            format!(
                                "balanced ternary pattern incompatible with `{}`",
                                self.checker.types.type_name(scr.ty)
                            ),
                        ))
                    }
                }
                Pattern::IntLit {
                    negative,
                    raw,
                    span,
                } => {
                    if !scr.ty.is_int() {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "integer pattern incompatible with scrutinee type `{}`",
                                self.checker.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    let mag = raw
                        .parse::<i128>()
                        .map_err(|_| CompileError::new(*span, "integer literal exceeds i128"))?;
                    let val = if *negative { -mag } else { mag };
                    let (lo, hi) = scr.ty.int_bounds().unwrap();
                    if !(lo..=hi).contains(&val) {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "integer pattern {val} out of range for `{}`",
                                self.checker.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    if scr.ty == Type::Trit {
                        let v = val as i8;
                        let idx = (v + 1) as usize;
                        if seen_trit[idx] {
                            return Err(CompileError::new(*span, "duplicate trit match arm"));
                        }
                        seen_trit[idx] = true;
                        Ok(TypedPattern::Trit(v))
                    } else {
                        let v = val as i64;
                        if !seen_ints.insert(v) {
                            return Err(CompileError::new(
                                *span,
                                "duplicate integer match pattern",
                            ));
                        }
                        Ok(TypedPattern::Int(v))
                    }
                }
                Pattern::Name { name, span } => {
                    has_non_exhaustive_pat = true;
                    if let Some(sig) = self.lookup_func(name, *span)? {
                        if self.in_global_init {
                            return Err(CompileError::new(
                                *span,
                                "predicate match patterns are not allowed in global initializers",
                            ));
                        }
                        if sig.params.len() != 1
                            || sig.params[0].0 != ParamMode::Val
                            || sig.return_type != Type::Bool
                            || !self
                                .checker
                                .types
                                .can_implicit_widen(scr.ty, sig.params[0].2)
                        {
                            return Err(CompileError::new(
                                    *span,
                                    format!(
                                        "predicate function '{name}' must take 1 `val` parameter compatible with `{}` and return `bool`",
                                        self.checker.types.type_name(scr.ty)
                                    ),
                                ));
                        }
                        return Ok(TypedPattern::Predicate {
                            func: sig.id,
                            widen_to: sig.params[0].2,
                        });
                    }
                    if let Some(entry) = self
                        .lookup_local_only(name)
                        .cloned()
                        .or(self.lookup_global(name, *span)?)
                    {
                        if entry.is_var {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "match pattern variable '{name}' must be an immutable `val`"
                                ),
                            ));
                        }
                        if !entry.is_global && !self.init.must_live.contains(&entry.id) {
                            return Err(CompileError::new(
                                *span,
                                format!("constant '{name}' may be uninitialized or moved in match pattern"),
                            ));
                        }
                        let eq_ok = if entry.ty == scr.ty {
                            match scr.ty {
                                Type::Enum(eid) => self.checker.types.is_unit_only_enum(eid),
                                Type::Struct(_) => false,
                                _ => true,
                            }
                        } else {
                            scr.ty.is_int()
                                && entry.ty.is_int()
                                && scr.ty.unify_numeric(entry.ty).is_some()
                        };
                        if !eq_ok {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "constant '{name}' of type `{}` cannot match `{}`",
                                    self.checker.types.type_name(entry.ty),
                                    self.checker.types.type_name(scr.ty)
                                ),
                            ));
                        }
                        return Ok(TypedPattern::ConstVar {
                            id: entry.id,
                            is_global: entry.is_global,
                            ty: entry.ty,
                        });
                    }
                    Err(CompileError::new(
                        *span,
                        format!("unknown constant or predicate '{name}' in match pattern"),
                    ))
                }
                Pattern::Path {
                    path,
                    generics,
                    bindings,
                    has_parens,
                    span,
                } => {
                    if *has_parens && bindings.is_empty() {
                        return Err(CompileError::new(
                            *span,
                            "unit enum variant pattern must omit '()'",
                        ));
                    }
                    // Could be qualified constant/predicate (no parens) or enum variant path!
                    if !*has_parens && generics.is_empty() && path.len() >= 2 {
                        if let Ok(mod_id) = resolve_module_path(
                            self.scope,
                            self.all_scopes,
                            &path[..path.len() - 1],
                            *span,
                        ) {
                            let sym = path.last().unwrap();
                            let tscope = &self.all_scopes[mod_id.0];
                            if let Some(gb) = tscope.export_globals.get(sym) {
                                has_non_exhaustive_pat = true;
                                let entry = gb.resolve(*span)?;
                                if entry.is_var {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "match pattern global '{}' must be an immutable `val`",
                                            path.join(".")
                                        ),
                                    ));
                                }
                                return Ok(TypedPattern::ConstVar {
                                    id: entry.id,
                                    is_global: true,
                                    ty: entry.ty,
                                });
                            }
                            if let Some(fb) = tscope.export_funcs.get(sym) {
                                has_non_exhaustive_pat = true;
                                if self.in_global_init {
                                    return Err(CompileError::new(
                                        *span,
                                        "predicate match patterns are not allowed in global initializers",
                                    ));
                                }
                                let sig = fb.resolve(*span)?;
                                if sig.params.len() != 1
                                    || sig.params[0].0 != ParamMode::Val
                                    || sig.return_type != Type::Bool
                                    || !self
                                        .checker
                                        .types
                                        .can_implicit_widen(scr.ty, sig.params[0].2)
                                {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "predicate function '{}' must take 1 `val` parameter compatible with `{}` and return `bool`",
                                            path.join("."),
                                            self.checker.types.type_name(scr.ty)
                                        ),
                                    ));
                                }
                                return Ok(TypedPattern::Predicate {
                                    func: sig.id,
                                    widen_to: sig.params[0].2,
                                });
                            }
                        }
                    }

                    let enum_path = &path[..path.len() - 1];
                    let variant = path.last().unwrap();
                    let enum_ty = if !generics.is_empty() {
                        if enum_path.is_empty() {
                            return Err(CompileError::new(
                                *span,
                                "generic arguments on enum pattern require enum type name",
                            ));
                        }
                        resolve_type(
                            &TypeRef {
                                is_var: false,
                                nullable: false,
                                path: enum_path.to_vec(),
                                generics: generics.clone(),
                                span: *span,
                            },
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.checker,
                            &self.subst,
                            true,
                            self.mono_depth,
                        )?
                    } else if (enum_path.is_empty()
                        || (enum_path.len() == 1 && enum_path[0] == "Result"))
                        && matches!(scr.ty,Type::Enum(id) if self.checker.types.result_types(id).is_some())
                    {
                        scr.ty
                    } else if enum_path.is_empty() {
                        return Err(CompileError::new(
                            *span,
                            "unqualified variant requires a Result scrutinee",
                        ));
                    } else if let Ok(ty) = resolve_type_path(
                        enum_path,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        false,
                        *span,
                    ) {
                        ty
                    } else if let Ok(GenericTypeTemplate::Enum(geid)) = resolve_generic_type_path(
                        enum_path,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        *span,
                    ) {
                        if let Type::Enum(scr_eid) = scr.ty {
                            if self
                                .checker
                                .types
                                .enum_origin(scr_eid)
                                .is_some_and(|(id, _)| id == geid.0)
                            {
                                scr.ty
                            } else {
                                return Err(CompileError::new(
                                    *span,
                                    format!(
                                        "enum pattern `{}.{variant}` does not match scrutinee type `{}`",
                                        enum_path.join("."),
                                        self.checker.types.type_name(scr.ty)
                                    ),
                                ));
                            }
                        } else {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "enum pattern `{}.{variant}` does not match scrutinee type `{}`",
                                    enum_path.join("."),
                                    self.checker.types.type_name(scr.ty)
                                ),
                            ));
                        }
                    } else {
                        resolve_type_path(
                            enum_path,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            false,
                            *span,
                        )?
                    };
                    let Type::Enum(eid) = enum_ty else {
                        return Err(CompileError::new(
                            *span,
                            format!("`{}` is not an enum type", enum_path.join(".")),
                        ));
                    };
                    if Type::Enum(eid) != scr.ty {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "enum pattern `{}.{}` does not match scrutinee type `{}`",
                                enum_path.join("."),
                                variant,
                                self.checker.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    let vdef = self.checker.types.enums[eid.0]
                        .variants
                        .iter()
                        .enumerate()
                        .find(|(_, v)| &v.name == variant)
                        .map(|(idx, v)| (idx, v.clone()));
                    let Some((vidx, vdef)) = vdef else {
                        return Err(CompileError::new(
                            *span,
                            format!("enum '{}' has no variant '{variant}'", enum_path.join(".")),
                        ));
                    };
                    if seen_variants[vidx] {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "duplicate match arm for '{}.{variant}'",
                                enum_path.join(".")
                            ),
                        ));
                    }
                    seen_variants[vidx] = true;
                    if bindings.len() != vdef.fields.len() {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "variant '{}.{variant}' expects {} pattern bindings, found {}",
                                enum_path.join("."),
                                vdef.fields.len(),
                                bindings.len()
                            ),
                        ));
                    }
                    let mut typed_bindings = Vec::with_capacity(bindings.len());
                    for (b, fdef) in bindings.iter().zip(&vdef.fields) {
                        match b {
                            PatternBinding::Wildcard(_) => {
                                typed_bindings.push((fdef.offset_trits, None, fdef.ty));
                            }
                            PatternBinding::Ident(bname, bspan) => {
                                if self.in_global_init {
                                    return Err(CompileError::new(
                                        *bspan,
                                        "enum pattern bindings are not allowed in global initializers",
                                    ));
                                }
                                if self.checker.types.is_move(fdef.ty) && !consumes_scrutinee {
                                    return Err(CompileError::new(
                                        *bspan,
                                        format!(
                                            "cannot move non-Copy payload '{bname}' out of borrowed enum; use `match move ...` or `_`"
                                        ),
                                    ));
                                }
                                let bid = self.alloc_pattern_binding(bname, fdef.ty, *bspan)?;
                                if self.checker.types.contains_iface_view(fdef.ty) {
                                    let origins = self.expr_origins(&scr);
                                    Rc::make_mut(&mut self.init.borrows)
                                        .var_borrows
                                        .insert((bid, false).into(), origins);
                                }
                                if self.checker.types.needs_drop(fdef.ty) {
                                    pat_owned_locals.push(bid);
                                }
                                typed_bindings.push((fdef.offset_trits, Some(bid), fdef.ty));
                            }
                        }
                    }
                    Ok(TypedPattern::EnumVariant {
                        enum_id: eid,
                        variant_idx: vidx,
                        bindings: typed_bindings,
                    })
                }
            })();

            let typed_pat = match pat_res {
                Ok(p) => p,
                Err(e) => {
                    self.func_scopes.pop();
                    self.pop_borrow_scope();
                    return Err(e);
                }
            };

            if let TypedPattern::Predicate { func, .. } = &typed_pat {
                self.record_call_sources(
                    BorrowCall::Direct(*func),
                    std::iter::once(&scr),
                    arm.span,
                );
            }
            let body_res = match &arm.body {
                MatchBody::Expr(e) => {
                    if as_expr {
                        self.check_expr_consume(e, hint.or(result_ty))
                            .map(|checked| {
                                (
                                    TypedBlock {
                                        owned_locals: Vec::new(),
                                        stmts: Vec::new(),
                                    },
                                    Some(checked),
                                    e.span,
                                )
                            })
                    } else {
                        self.check_expr(e, None).map(|checked| {
                            (
                                TypedBlock {
                                    owned_locals: Vec::new(),
                                    stmts: vec![TypedStmt::Expr(checked)],
                                },
                                None,
                                e.span,
                            )
                        })
                    }
                }
                MatchBody::Block(b) => {
                    if as_expr {
                        self.check_value_block_ctx(b, hint.or(result_ty), true)
                            .map(|(tb, val)| {
                                let s = val.span;
                                (tb, Some(val), s)
                            })
                    } else {
                        self.check_block(b).map(|tb| (tb, None, b.span))
                    }
                }
            };

            self.func_scopes.pop();
            self.pop_borrow_scope();

            let (body, arm_res, arm_span) = body_res?;
            if as_expr {
                let checked = arm_res.as_ref().unwrap();
                self.validate_escape(
                    &self.expr_origins(checked),
                    self.local_scopes.len(),
                    checked.span,
                )?;
                result_ty = Some(match result_ty {
                    None => checked.ty,
                    Some(prev) => self
                        .checker
                        .types
                        .unify_branch(prev, checked.ty)
                        .ok_or_else(|| {
                            CompileError::new(
                                arm_span,
                                format!(
                                    "match arm type `{}` incompatible with `{}`",
                                    self.checker.types.type_name(checked.ty),
                                    self.checker.types.type_name(prev)
                                ),
                            )
                        })?,
                });
            }
            if self.reachable {
                reachable_inits.push(self.init.clone());
            }
            typed_arms.push(TypedMatchArm {
                pattern: typed_pat,
                pattern_owned_locals: pat_owned_locals,
                body,
                result: arm_res,
            });
        }

        let naturally_exhaustive = !has_non_exhaustive_pat
            && match scr.ty {
                Type::Trit => seen_trit.iter().all(|&b| b),
                Type::Bool => seen_bool.iter().all(|&b| b),
                Type::Enum(_) => seen_variants.iter().all(|&b| b),
                _ => false,
            };
        if !saw_wildcard && !naturally_exhaustive {
            return Err(CompileError::new(
                m.span,
                format!(
                    "non-exhaustive `match` on `{}` (cover all values or include `_`)",
                    self.checker.types.type_name(scr.ty)
                ),
            ));
        }

        if !reachable_inits.is_empty() {
            self.init = InitState::join_all(&reachable_inits);
            self.reachable = true;
        } else {
            self.reachable = false;
        }
        if as_expr {
            let final_ty = result_ty.ok_or_else(|| {
                CompileError::new(m.span, "match expression must contain at least one arm")
            })?;
            for arm in &mut typed_arms {
                if let Some(res) = arm.result.take() {
                    let span = res.span;
                    arm.result = Some(self.coerce_to(res, final_ty, span)?);
                }
            }
        }
        Ok((scr, consumes_scrutinee, typed_arms, result_ty))
    }
}
