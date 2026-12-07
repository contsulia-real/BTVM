//! Submodule extracted from check.rs.

use super::*;

mod asm;
mod assign;
mod control;
mod match_stmt;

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
                    mutated_locals: std::cell::RefCell::new(HashSet::new()),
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
                    extern_link: None,
                    mod_id: Some(ModuleId(self.scope.mod_id)),
                    span: decl.span,
                    source_file: self
                        .checker
                        .module_sources
                        .get(self.scope.mod_id)
                        .map(|(p, _)| p.clone()),
                    closure_captures: Vec::new(),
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
            g.is_var || (!self.checker.types.is_tuple(g.ty) && Self::type_has_interior_mut(g.ty))
        } else {
            let local = &self.locals[id.0];
            local.is_var
                || ((!local.is_param || local.is_move_param)
                    && !self.checker.types.is_tuple(local.ty)
                    && Self::type_has_interior_mut(local.ty))
        }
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
            Stmt::Binding(_) | Stmt::Assign { .. } => self.check_assign_or_binding_stmt(stmt),
            Stmt::TupleDestruct {
                mutability,
                names,
                init,
                span,
            } => self.check_tuple_destruct(*mutability, names, init, *span),
            Stmt::If { .. }
            | Stmt::For { .. }
            | Stmt::While { .. }
            | Stmt::Loop { .. }
            | Stmt::Break(_)
            | Stmt::Continue(_)
            | Stmt::Return { .. } => self.check_control_stmt(stmt),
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
        if self.checker.types.needs_drop(ty)
            && let Some(scope_vec) = self.block_owned_stack.last_mut()
        {
            scope_vec.push(id);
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
            if let Some(prev) = self.local_scopes.last().and_then(|s| s.get(name))
                && prev.decl_span.line > 0
            {
                err = err.with_note(
                    prev.decl_span,
                    format!("previous declaration of '{name}' here"),
                );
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

    pub(super) fn check_tuple_destruct(
        &mut self,
        mutability: Mutability,
        names: &[Option<String>],
        init: &Expr,
        span: Span,
    ) -> Result<Vec<TypedStmt>, CompileError> {
        let init_typed = self.check_expr_consume(init, None)?;
        let Some(elem_tys) = self.checker.types.tuple_elems(init_typed.ty) else {
            return Err(CompileError::new(
                init.span,
                format!(
                    "cannot destructure non-tuple type `{}`",
                    self.checker.types.type_name(init_typed.ty)
                ),
            ));
        };
        if elem_tys.len() != names.len() {
            return Err(CompileError::new(
                span,
                format!(
                    "tuple destructuring expects {} element(s), found {}",
                    elem_tys.len(),
                    names.len()
                ),
            ));
        }
        let origins = self.expr_origins(&init_typed);
        let is_var = mutability == Mutability::Var;
        let mut bindings = Vec::with_capacity(names.len());
        for (name_opt, elem_ty) in names.iter().zip(elem_tys) {
            let Some(name) = name_opt else {
                bindings.push(None);
                continue;
            };
            if self.name_in_current_scope(name) {
                return Err(CompileError::new(
                    span,
                    format!("duplicate variable '{name}' in tuple destructuring"),
                ));
            }
            let bind = BindingStmt {
                is_pub: false,
                mutability,
                name: name.clone(),
                ty: None,
                init: None,
                extern_link: None,
                span,
            };
            let id = self.alloc_local(&bind, elem_ty);
            self.init.mark_init(id);
            if self.checker.types.contains_iface_view(elem_ty) {
                Rc::make_mut(&mut self.init.borrows)
                    .var_borrows
                    .insert((id, false).into(), origins.clone());
            }
            let _ = is_var;
            bindings.push(Some(id));
        }
        Ok(vec![TypedStmt::TupleDestruct {
            init: init_typed,
            bindings,
        }])
    }
}
