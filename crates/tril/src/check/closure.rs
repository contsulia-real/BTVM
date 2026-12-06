use std::cell::RefCell;

use super::*;

fn collect_free_in_expr(expr: &Expr, bound: &mut HashSet<String>, out: &mut Vec<String>) {
    match &expr.kind {
        ExprKind::Ident(name) => {
            if !bound.contains(name) && !out.contains(name) {
                out.push(name.clone());
            }
        }
        ExprKind::Move(e)
        | ExprKind::Spread(e)
        | ExprKind::Try(e)
        | ExprKind::Unary { expr: e, .. }
        | ExprKind::Cast { expr: e, .. }
        | ExprKind::GenericInst { target: e, .. } => {
            collect_free_in_expr(e, bound, out);
        }
        ExprKind::StringInterp(parts) => {
            for p in parts {
                if let StringInterpPart::Expr(e) = p {
                    collect_free_in_expr(e, bound, out);
                }
            }
        }
        ExprKind::StructLit { fields, .. } => {
            for (_, e, _) in fields {
                collect_free_in_expr(e, bound, out);
            }
        }
        ExprKind::VecLit(elems) | ExprKind::TupleLit(elems) => {
            for e in elems {
                collect_free_in_expr(e, bound, out);
            }
        }
        ExprKind::VecRepeat { value, .. } => collect_free_in_expr(value, bound, out),
        ExprKind::Range { start, end, .. } => {
            collect_free_in_expr(start, bound, out);
            collect_free_in_expr(end, bound, out);
        }
        ExprKind::Call { callee, args, .. } => {
            collect_free_in_expr(callee, bound, out);
            for a in args {
                collect_free_in_expr(a, bound, out);
            }
        }
        ExprKind::MemberAccess { target, .. } => collect_free_in_expr(target, bound, out),
        ExprKind::MemberCall { target, args, .. } => {
            collect_free_in_expr(target, bound, out);
            for a in args {
                collect_free_in_expr(a, bound, out);
            }
        }
        ExprKind::Index { target, index } => {
            collect_free_in_expr(target, bound, out);
            collect_free_in_expr(index, bound, out);
        }
        ExprKind::PrefixCall { arg, .. } => collect_free_in_expr(arg, bound, out),
        ExprKind::InfixCall { lhs, rhs, .. } | ExprKind::Binary { lhs, rhs, .. } => {
            collect_free_in_expr(lhs, bound, out);
            collect_free_in_expr(rhs, bound, out);
        }
        ExprKind::UnsafeBlock(b) => collect_free_in_block(b, bound, out),
        ExprKind::IfExpr {
            cond,
            then_block,
            else_block,
        } => {
            collect_free_in_expr(cond, bound, out);
            collect_free_in_block(then_block, bound, out);
            collect_free_in_block(else_block, bound, out);
        }
        ExprKind::Match(m) => collect_free_in_match(m, bound, out),
        ExprKind::Closure { params, body, .. } => {
            let mut inner_bound = bound.clone();
            for p in params {
                inner_bound.insert(p.name.clone());
            }
            match body {
                ClosureBody::Expr(e) => collect_free_in_expr(e, &mut inner_bound, out),
                ClosureBody::Block(b) => collect_free_in_block(b, &mut inner_bound, out),
            }
        }
        ExprKind::IntLit(_)
        | ExprKind::TritLit { .. }
        | ExprKind::FloatLit(_)
        | ExprKind::BoolLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::NullLit => {}
    }
}

fn collect_free_in_match(m: &MatchNode, bound: &mut HashSet<String>, out: &mut Vec<String>) {
    collect_free_in_expr(&m.scrutinee, bound, out);
    for arm in &m.arms {
        let mut arm_bound = bound.clone();
        if let Pattern::Path { bindings, .. } = &arm.pattern {
            for b in bindings {
                if let PatternBinding::Ident(n, _) = b {
                    arm_bound.insert(n.clone());
                }
            }
        }
        match &arm.body {
            MatchBody::Expr(e) => collect_free_in_expr(e, &mut arm_bound, out),
            MatchBody::Block(b) => collect_free_in_block(b, &mut arm_bound, out),
        }
    }
}

fn collect_free_in_block(block: &Block, bound: &mut HashSet<String>, out: &mut Vec<String>) {
    let mut local_bound = bound.clone();
    for stmt in &block.stmts {
        collect_free_in_stmt(stmt, &mut local_bound, out);
    }
}

fn collect_free_in_stmt(stmt: &Stmt, bound: &mut HashSet<String>, out: &mut Vec<String>) {
    match stmt {
        Stmt::Binding(b) => {
            if let Some(init) = &b.init {
                collect_free_in_expr(init, bound, out);
            }
            bound.insert(b.name.clone());
        }
        Stmt::TupleDestruct { names, init, .. } => {
            collect_free_in_expr(init, bound, out);
            for n in names.iter().flatten() {
                bound.insert(n.clone());
            }
        }
        Stmt::LocalFunc(f) => {
            bound.insert(f.name.clone());
        }
        Stmt::Assign { target, value, .. } => {
            match &target.root {
                AssignRoot::Ident(name) => {
                    if !bound.contains(name) && !out.contains(name) {
                        out.push(name.clone());
                    }
                }
                AssignRoot::Deref(e) => collect_free_in_expr(e, bound, out),
            }
            for step in &target.steps {
                if let AssignStep::Index(idx, _) = step {
                    collect_free_in_expr(idx, bound, out);
                }
            }
            collect_free_in_expr(value, bound, out);
        }
        Stmt::If {
            cond,
            then_block,
            else_branch,
            ..
        } => {
            collect_free_in_expr(cond, bound, out);
            collect_free_in_block(then_block, bound, out);
            if let Some(eb) = else_branch {
                match eb {
                    ElseBranch::ElseIf(inner) => collect_free_in_stmt(inner, bound, out),
                    ElseBranch::Block(b) => collect_free_in_block(b, bound, out),
                }
            }
        }
        Stmt::While { cond, body, .. } => {
            collect_free_in_expr(cond, bound, out);
            collect_free_in_block(body, bound, out);
        }
        Stmt::Loop { body, .. } | Stmt::Unsafe { body, .. } => {
            collect_free_in_block(body, bound, out);
        }
        Stmt::For {
            var_name,
            tuple_names,
            iter,
            body,
            ..
        } => {
            collect_free_in_expr(iter, bound, out);
            let mut loop_bound = bound.clone();
            if !var_name.is_empty() {
                loop_bound.insert(var_name.clone());
            }
            for n in tuple_names.iter().flatten() {
                loop_bound.insert(n.clone());
            }
            collect_free_in_block(body, &mut loop_bound, out);
        }
        Stmt::Match(m) => collect_free_in_match(m, bound, out),
        Stmt::Return { value: Some(v), .. } | Stmt::Expr { expr: v, .. } => {
            collect_free_in_expr(v, bound, out);
        }
        Stmt::Asm(_) | Stmt::Break(_) | Stmt::Continue(_) | Stmt::Return { value: None, .. } => {}
    }
}

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(super) fn make_func_value_thunk(
        &mut self,
        sig: &FuncSig,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if sig.is_variadic {
            return Err(CompileError::new(
                span,
                "variadic functions cannot be used as first-class function values",
            ));
        }
        let param_specs: Vec<(ParamMode, Type)> =
            sig.params.iter().map(|(m, _, t)| (*m, *t)).collect();
        let ftid = self
            .checker
            .types
            .intern_func_type(param_specs, sig.return_type);
        let thunk_id = if let Some(&cached) = self.checker.func_thunks.get(&sig.id) {
            cached
        } else {
            let tid = FuncId(self.checker.funcs.len());
            let mut locals = Vec::with_capacity(1 + sig.params.len());
            let mut param_ids = Vec::with_capacity(1 + sig.params.len());
            let env_vid = VarId(0);
            locals.push(TypedVar {
                id: env_vid,
                name: "__env".into(),
                ty: Type::I27,
                is_param: true,
                is_var: false,
                is_move_param: false,
                is_borrowed_ptr: false,
            });
            param_ids.push(env_vid);

            let mut call_args = Vec::with_capacity(sig.params.len());
            for (i, (mode, pname, pty)) in sig.params.iter().enumerate() {
                let vid = VarId(i + 1);
                locals.push(TypedVar {
                    id: vid,
                    name: pname.clone(),
                    ty: *pty,
                    is_param: true,
                    is_var: *mode == ParamMode::Var,
                    is_move_param: *mode == ParamMode::Move,
                    is_borrowed_ptr: false,
                });
                param_ids.push(vid);
                let kind = if *mode == ParamMode::Move && self.checker.types.is_move(*pty) {
                    TypedExprKind::Move { id: vid }
                } else {
                    TypedExprKind::Var {
                        id: vid,
                        is_global: false,
                    }
                };
                call_args.push(TypedExpr {
                    kind,
                    ty: *pty,
                    span,
                });
            }
            let call_expr = TypedExpr {
                kind: TypedExprKind::Call {
                    func: sig.id,
                    args: call_args,
                },
                ty: sig.return_type,
                span,
            };
            let stmts = if sig.return_type == Type::Unit {
                vec![
                    TypedStmt::Expr(call_expr),
                    TypedStmt::Return { value: None },
                ]
            } else {
                vec![TypedStmt::Return {
                    value: Some(call_expr),
                }]
            };
            self.checker.funcs.push(Some(TypedFunc {
                id: tid,
                symbol: format!("__thunk_{}_{}", sig.symbol, tid.0),
                params: param_ids,
                return_type: sig.return_type,
                locals,
                body: TypedBlock {
                    owned_locals: Vec::new(),
                    stmts,
                },
                extern_link: None,
                mod_id: Some(ModuleId(self.scope.mod_id)),
                span,
                source_file: None,
                closure_captures: Vec::new(),
            }));
            self.checker.func_thunks.insert(sig.id, tid);
            tid
        };

        Ok(TypedExpr {
            kind: TypedExprKind::MakeClosure {
                func: thunk_id,
                env: None,
                captures: Vec::new(),
                is_var: false,
            },
            ty: Type::Func(ftid, false),
            span,
        })
    }

    pub(super) fn check_closure_expr(
        &mut self,
        params: &[ClosureParam],
        return_type: Option<&TypeRef>,
        body: &ClosureBody,
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let hint_sig = match hint {
            Some(Type::Func(fid, _)) => Some(self.checker.types.func_type_def(fid).clone()),
            _ => None,
        };
        if let Some(ref hs) = hint_sig
            && hs.params.len() != params.len()
        {
            return Err(CompileError::new(
                span,
                format!(
                    "closure expects {} parameter(s) from context, found {}",
                    hs.params.len(),
                    params.len()
                ),
            ));
        }

        let mut resolved_params = Vec::with_capacity(params.len());
        let mut bound = HashSet::new();
        for (i, p) in params.iter().enumerate() {
            if !bound.insert(p.name.clone()) {
                return Err(CompileError::new(
                    p.span,
                    format!("duplicate closure parameter '{}'", p.name),
                ));
            }
            let (mode, pty) = if let Some(ref ty_ref) = p.ty {
                let t = resolve_type(
                    ty_ref,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
                )?;
                (p.mode, t)
            } else if let Some(ref hs) = hint_sig {
                let (hmode, hty) = hs.params[i];
                let eff_mode = if p.mode == ParamMode::Val {
                    hmode
                } else {
                    p.mode
                };
                (eff_mode, hty)
            } else {
                return Err(CompileError::new(
                    p.span,
                    format!(
                        "closure parameter '{}' requires a type annotation or function-type context",
                        p.name
                    ),
                ));
            };
            resolved_params.push((mode, p.name.clone(), pty, p.span));
        }

        let explicit_ret = if let Some(rt) = return_type {
            Some(resolve_type(
                rt,
                ModuleId(self.scope.mod_id),
                self.all_scopes,
                self.checker,
                &self.subst,
                true,
                self.mono_depth,
            )?)
        } else {
            hint_sig.as_ref().map(|hs| hs.return_type)
        };

        // Collect free names referenced in closure body that resolve to outer locals.
        let mut free_names = Vec::new();
        match body {
            ClosureBody::Expr(e) => collect_free_in_expr(e, &mut bound, &mut free_names),
            ClosureBody::Block(b) => collect_free_in_block(b, &mut bound, &mut free_names),
        }
        let mut outer_captures: Vec<(String, VarEntry)> = Vec::new();
        for name in free_names {
            if let Some(entry) = self.lookup_local_only(&name).cloned() {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "closures in global initializers cannot capture local variables",
                    ));
                }
                if !self.init.must.contains(&entry.id) {
                    return Err(CompileError::new(
                        span,
                        format!("captured variable '{name}' used before definite initialization"),
                    ));
                }
                if !self.init.must_live.contains(&entry.id) {
                    return Err(self.attach_move_note(
                        CompileError::new(span, format!("cannot capture moved variable '{name}'")),
                        entry.id,
                        &name,
                    ));
                }
                outer_captures.push((name, entry));
            }
        }

        let cid = FuncId(self.checker.funcs.len());
        self.checker.funcs.push(None);
        let symbol = format!("{}__closure_{}", self.symbol_prefix, cid.0);

        let mut nested_locals = Vec::new();
        let mut param_ids = Vec::new();
        let mut init = InitState::with_globals(Rc::clone(&self.checker.global_borrows));
        let mut local_scope = HashMap::new();
        let mut var_decl_spans = HashMap::new();

        // Param 0: __env: i27
        let env_vid = VarId(0);
        nested_locals.push(TypedVar {
            id: env_vid,
            name: "__env".into(),
            ty: Type::I27,
            is_param: true,
            is_var: false,
            is_move_param: false,
            is_borrowed_ptr: false,
        });
        param_ids.push(env_vid);
        init.mark_init(env_vid);

        // Params 1..=N
        for (mode, pname, pty, pspan) in &resolved_params {
            let vid = VarId(nested_locals.len());
            nested_locals.push(TypedVar {
                id: vid,
                name: pname.clone(),
                ty: *pty,
                is_param: true,
                is_var: *mode == ParamMode::Var,
                is_move_param: *mode == ParamMode::Move,
                is_borrowed_ptr: false,
            });
            param_ids.push(vid);
            init.mark_init(vid);
            var_decl_spans.insert(vid, *pspan);
            local_scope.insert(
                pname.clone(),
                VarEntry {
                    id: vid,
                    ty: *pty,
                    is_var: *mode == ParamMode::Var,
                    is_global: false,
                    is_move_param: *mode == ParamMode::Move,
                    decl_span: *pspan,
                },
            );
        }

        // Captured outer locals (loaded via `borrowed_ptr_locals` from `__env` in lower.rs).
        let mut capture_vids: Vec<(VarId, u32)> = Vec::with_capacity(outer_captures.len());
        for (idx, (cname, entry)) in outer_captures.iter().enumerate() {
            let vid = VarId(nested_locals.len());
            nested_locals.push(TypedVar {
                id: vid,
                name: cname.clone(),
                ty: entry.ty,
                is_param: true,
                is_var: entry.is_var,
                is_move_param: false,
                is_borrowed_ptr: true,
            });
            init.mark_init(vid);
            var_decl_spans.insert(vid, entry.decl_span);
            local_scope.insert(
                cname.clone(),
                VarEntry {
                    id: vid,
                    ty: entry.ty,
                    is_var: entry.is_var,
                    is_global: false,
                    is_move_param: false,
                    decl_span: entry.decl_span,
                },
            );
            capture_vids.push((vid, (idx as u32) * 27));
        }

        let tentative_ret = explicit_ret.unwrap_or(Type::Unit);
        let mut nested = FnChecker {
            checker: self.checker,
            scope: self.scope,
            all_scopes: self.all_scopes,
            local_scopes: vec![local_scope],
            func_scopes: vec![HashMap::new()],
            block_owned_stack: Vec::new(),
            locals: nested_locals,
            init,
            return_type: tentative_ret,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: false,
            in_unsafe: self.in_unsafe,
            active_borrows: Vec::new(),
            expr_borrows: Box::default(),
            symbol_prefix: symbol.clone(),
            subst: self.subst.clone(),
            mono_depth: self.mono_depth,
            local_func_cache: HashMap::new(),
            var_decl_spans,
            move_spans: HashMap::new(),
            mutated_locals: RefCell::new(HashSet::new()),
        };

        let (typed_body, final_ret) = match body {
            ClosureBody::Expr(expr_body) => {
                let te = if explicit_ret == Some(Type::Unit) {
                    nested.check_expr(expr_body, Some(Type::Unit))?
                } else {
                    let raw = nested.check_expr_consume(expr_body, explicit_ret)?;
                    if let Some(expected) = explicit_ret {
                        nested.coerce_to(raw, expected, expr_body.span)?
                    } else {
                        raw
                    }
                };
                let rty = explicit_ret.unwrap_or(te.ty);
                if rty != Type::Unit && nested.checker.types.contains_iface_view(rty) {
                    let origins = nested.expr_origins(&te);
                    nested.validate_escape(&origins, 0, expr_body.span)?;
                }
                let stmts = if rty == Type::Unit {
                    vec![TypedStmt::Expr(te), TypedStmt::Return { value: None }]
                } else {
                    vec![TypedStmt::Return { value: Some(te) }]
                };
                (
                    TypedBlock {
                        owned_locals: Vec::new(),
                        stmts,
                    },
                    rty,
                )
            }
            ClosureBody::Block(block_body) => {
                let rty = explicit_ret.unwrap_or(Type::Unit);
                nested.return_type = rty;
                let mut tb = nested.check_block(block_body)?;
                if rty != Type::Unit && nested.reachable {
                    return Err(CompileError::new(
                        block_body.span,
                        format!(
                            "not all paths in closure return a value of type `{}`",
                            nested.checker.types.type_name(rty)
                        ),
                    ));
                }
                if rty == Type::Unit && nested.reachable {
                    tb.stmts.push(TypedStmt::Return { value: None });
                }
                (tb, rty)
            }
        };

        let mutated = nested.mutated_locals.into_inner();
        let final_locals = nested.locals;
        let source_file = self
            .checker
            .module_sources
            .get(self.scope.mod_id)
            .map(|(p, _)| p.clone());

        self.checker.funcs[cid.0] = Some(TypedFunc {
            id: cid,
            symbol,
            params: param_ids,
            return_type: final_ret,
            locals: final_locals,
            body: typed_body,
            extern_link: None,
            mod_id: Some(ModuleId(self.scope.mod_id)),
            span,
            source_file,
            closure_captures: capture_vids.clone(),
        });

        let mut closure_is_var = false;
        let mut cap_places: Vec<(TypedPlace, bool)> = Vec::with_capacity(outer_captures.len());
        let env_expr = if outer_captures.is_empty() {
            None
        } else {
            let mut env_fields_ty = Vec::with_capacity(outer_captures.len());
            let mut env_fields_init = Vec::with_capacity(outer_captures.len());
            for (idx, ((_, entry), &(cap_vid, off))) in
                outer_captures.iter().zip(&capture_vids).enumerate()
            {
                let cap_is_var = mutated.contains(&cap_vid);
                if cap_is_var {
                    closure_is_var = true;
                }
                let outer_path = PlacePath {
                    root: (entry.id, false),
                    steps: Vec::new(),
                };
                if cap_is_var {
                    self.check_exclusive_borrow(&outer_path, span, "mutably capture in closure")?;
                } else {
                    self.check_shared_borrow(&outer_path, span)?;
                }
                let ptr_ty = Type::Ptr(self.checker.types.intern_ptr(entry.ty, cap_is_var, false));
                let place = TypedPlace {
                    root: TypedPlaceRoot::Var {
                        id: entry.id,
                        is_global: false,
                    },
                    steps: Vec::new(),
                    ty: entry.ty,
                };
                cap_places.push((place.clone(), cap_is_var));
                env_fields_ty.push(ptr_ty);
                env_fields_init.push((
                    off,
                    TypedExpr {
                        kind: TypedExprKind::PtrOf { place },
                        ty: ptr_ty,
                        span,
                    },
                ));
                let _ = idx;
            }
            let env_ty = self.checker.types.intern_tuple(env_fields_ty);
            let Type::Struct(env_sid) = env_ty else {
                unreachable!("non-empty capture env is a tuple struct");
            };
            Some(Box::new(TypedExpr {
                kind: TypedExprKind::StructLit {
                    struct_id: env_sid,
                    fields: env_fields_init,
                },
                ty: env_ty,
                span,
            }))
        };

        let param_specs: Vec<(ParamMode, Type)> = resolved_params
            .into_iter()
            .map(|(m, _, t, _)| (m, t))
            .collect();
        let ftid = self.checker.types.intern_func_type(param_specs, final_ret);
        Ok(TypedExpr {
            kind: TypedExprKind::MakeClosure {
                func: cid,
                env: env_expr,
                captures: cap_places,
                is_var: closure_is_var,
            },
            ty: Type::Func(ftid, closure_is_var),
            span,
        })
    }

    pub(super) fn check_closure_call_on_typed(
        &mut self,
        callee_typed: TypedExpr,
        func_ty: FuncTypeId,
        fn_is_var: bool,
        args: &[Expr],
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let fdef = self.checker.types.func_type_def(func_ty).clone();
        if args.len() != fdef.params.len() {
            return Err(CompileError::new(
                span,
                format!(
                    "function value expects {} argument(s), found {}",
                    fdef.params.len(),
                    args.len()
                ),
            ));
        }
        let callee_path = self.extract_path_from_typed_expr(&callee_typed);
        let is_val_func_param = matches!(
            callee_typed.kind,
            TypedExprKind::Var { id, is_global: false } if self.locals[id.0].is_param
        );
        if fn_is_var && callee_path.is_some() && !is_val_func_param {
            self.validate_mutable_lvalue_from_typed(&callee_typed)?;
        }
        let callee_borrow = callee_path.map(|p| ActiveBorrow {
            source: ActiveSource::Place(p),
            exclusive: fn_is_var,
            reason: "function value call",
            span: callee_typed.span,
        });
        if let Some(ref b) = callee_borrow {
            self.active_borrows.push(b.clone());
        }
        let res = (|| {
            let mut typed_args = Vec::with_capacity(args.len());
            let mut pushed = 0usize;
            let arg_res: Result<(), CompileError> = (|| {
                for (arg, &(mode, pty)) in args.iter().zip(&fdef.params) {
                    let typed = match mode {
                        ParamMode::Var => {
                            let te = self.check_expr_base(arg, Some(pty))?;
                            if te.ty != pty {
                                return Err(CompileError::new(
                                    arg.span,
                                    format!(
                                        "`var` argument type must match `{}` exactly, found `{}`",
                                        self.checker.types.type_name(pty),
                                        self.checker.types.type_name(te.ty)
                                    ),
                                ));
                            }
                            let path = self.validate_mutable_lvalue_from_typed(&te)?;
                            if let Some(p) = path {
                                self.check_exclusive_borrow(
                                    &p,
                                    arg.span,
                                    "pass as `var` argument",
                                )?;
                                self.active_borrows.push(ActiveBorrow {
                                    source: ActiveSource::Place(p),
                                    exclusive: true,
                                    reason: "`var` argument",
                                    span: arg.span,
                                });
                                pushed += 1;
                            }
                            te
                        }
                        ParamMode::Move => {
                            let te = self.check_expr_consume(arg, Some(pty))?;
                            self.coerce_to(te, pty, arg.span)?
                        }
                        ParamMode::Val => {
                            let te = self.check_expr(arg, Some(pty))?;
                            let coerced = self.coerce_to(te, pty, arg.span)?;
                            if let Some(p) = self.extract_path_from_typed_expr(&coerced) {
                                self.active_borrows.push(ActiveBorrow {
                                    source: ActiveSource::Place(p),
                                    exclusive: false,
                                    reason: "function argument",
                                    span: arg.span,
                                });
                                pushed += 1;
                            }
                            coerced
                        }
                    };
                    typed_args.push(typed);
                }
                Ok(())
            })();
            for _ in 0..pushed {
                self.active_borrows.pop();
            }
            arg_res?;
            Ok(TypedExpr {
                kind: TypedExprKind::ClosureCall {
                    callee: Box::new(callee_typed),
                    func_ty,
                    args: typed_args,
                },
                ty: fdef.return_type,
                span,
            })
        })();
        if callee_borrow.is_some() {
            self.active_borrows.pop();
        }
        res
    }
}
