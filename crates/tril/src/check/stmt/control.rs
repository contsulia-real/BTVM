use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(super) fn check_control_stmt(
        &mut self,
        stmt: &Stmt,
    ) -> Result<Vec<TypedStmt>, CompileError> {
        match stmt {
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
                tuple_names,
                iter,
                body,
                span,
            } => {
                let iter_typed = self.check_expr(iter, None)?;
                let is_range = self.checker.types.is_range_type(iter_typed.ty).is_some();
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
                    _ if is_range => Type::I27,
                    _ => {
                        return Err(CompileError::new(
                            iter.span,
                            format!(
                                "`for` expects a `vec<T, N>`, `list<T>`, `Range`, or `RangeInclusive`, found `{}`",
                                self.checker.types.type_name(iter_typed.ty)
                            ),
                        ));
                    }
                };
                if *is_var && !is_range {
                    self.validate_mutable_lvalue_from_typed(&iter_typed)?;
                }
                let lock_path = if is_range {
                    None
                } else {
                    self.extract_path_from_typed_expr(&iter_typed)
                };
                if let Some(ref p) = lock_path {
                    if *is_var {
                        self.check_exclusive_borrow(p, *span, "mutably iterate over")?;
                    } else {
                        self.check_shared_borrow(p, *span)?;
                    }
                }
                let base_locals = self.locals.len();
                let mut tuple_entries: Vec<(u32, String, VarId, Type)> = Vec::new();
                if !tuple_names.is_empty() {
                    let Type::Struct(sid) = elem_ty else {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "cannot destructure non-tuple loop element `{}`",
                                self.checker.types.type_name(elem_ty)
                            ),
                        ));
                    };
                    if !self.checker.types.structs[sid.0].is_tuple {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "cannot destructure non-tuple loop element `{}`",
                                self.checker.types.type_name(elem_ty)
                            ),
                        ));
                    }
                    let fields = self.checker.types.structs[sid.0].fields.clone();
                    if fields.len() != tuple_names.len() {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "tuple pattern in `for` expects {} element(s), found {}",
                                fields.len(),
                                tuple_names.len()
                            ),
                        ));
                    }
                    let mut seen = HashSet::new();
                    for (idx, name_opt) in tuple_names.iter().enumerate() {
                        if let Some(bname) = name_opt {
                            if !seen.insert(bname.as_str()) {
                                return Err(CompileError::new(
                                    *span,
                                    format!("duplicate tuple pattern binding '{bname}'"),
                                ));
                            }
                            if self.name_in_current_scope(bname) {
                                return Err(CompileError::new(
                                    *span,
                                    format!("duplicate loop variable '{bname}'"),
                                ));
                            }
                            let fdef = &fields[idx];
                            tuple_entries.push((
                                fdef.offset_trits,
                                bname.clone(),
                                VarId(0),
                                fdef.ty,
                            ));
                        }
                    }
                } else if self.name_in_current_scope(var_name) {
                    return Err(CompileError::new(
                        *span,
                        format!("duplicate loop variable '{var_name}'"),
                    ));
                }

                let var_id = VarId(self.locals.len());
                let loop_var_name = if tuple_names.is_empty() {
                    var_name.clone()
                } else {
                    format!("__for_tup_{}", var_id.0)
                };
                self.locals.push(TypedVar {
                    id: var_id,
                    name: loop_var_name.clone(),
                    ty: elem_ty,
                    is_var: *is_var,
                    is_param: !is_range,
                    is_move_param: false,
                    is_borrowed_ptr: !is_range,
                });

                self.expr_borrows
                    .var_scope_depth
                    .insert(var_id, self.local_scopes.len() + 1);
                self.var_decl_spans.insert(var_id, *span);
                let mut entry_init = self.init.clone();
                let entry_reach = self.reachable;
                if self.checker.types.contains_iface_view(elem_ty) {
                    let origins = self.expr_origins(&iter_typed);
                    Rc::make_mut(&mut entry_init.borrows)
                        .var_borrows
                        .insert((var_id, false).into(), origins.clone());
                }
                for (_, bname, slot_id, fty) in &mut tuple_entries {
                    let bvid = VarId(self.locals.len());
                    *slot_id = bvid;
                    self.locals.push(TypedVar {
                        id: bvid,
                        name: bname.clone(),
                        ty: *fty,
                        is_var: *is_var,
                        is_param: true,
                        is_move_param: false,
                        is_borrowed_ptr: true,
                    });
                    self.expr_borrows
                        .var_scope_depth
                        .insert(bvid, self.local_scopes.len() + 1);
                    self.var_decl_spans.insert(bvid, *span);
                    if self.checker.types.contains_iface_view(*fty) {
                        let origins = self.expr_origins(&iter_typed);
                        Rc::make_mut(&mut entry_init.borrows)
                            .var_borrows
                            .insert((bvid, false).into(), origins);
                    }
                    if *is_var && let Some(path) = &lock_path {
                        self.expr_borrows.iter_sources.insert(bvid, path.root);
                    }
                }
                let saved_locals = self.locals.len();
                entry_init.retain_below(saved_locals);
                let mut header_init = entry_init.clone();
                header_init.mark_init(var_id);
                for &(_, _, bvid, _) in &tuple_entries {
                    header_init.mark_init(bvid);
                }

                let mut typed_body = None;
                let mut final_breaks = Vec::new();
                if *is_var && let Some(path) = &lock_path {
                    self.expr_borrows.iter_sources.insert(var_id, path.root);
                }
                let tuple_bindings: Vec<(u32, VarId)> = tuple_entries
                    .iter()
                    .map(|&(off, _, bvid, _)| (off, bvid))
                    .collect();
                self.with_borrow_guard(lock_path, *is_var, "for loop", *span, |this| {
                    this.local_scopes.push(HashMap::new());
                    let scope_map = this.local_scopes.last_mut().unwrap();
                    if tuple_entries.is_empty() {
                        scope_map.insert(
                            loop_var_name.clone(),
                            VarEntry {
                                id: var_id,
                                ty: elem_ty,
                                is_var: *is_var,
                                is_global: false,
                                is_move_param: false,
                                decl_span: *span,
                            },
                        );
                    } else {
                        for &(_, ref bname, bvid, fty) in &tuple_entries {
                            scope_map.insert(
                                bname.clone(),
                                VarEntry {
                                    id: bvid,
                                    ty: fty,
                                    is_var: *is_var,
                                    is_global: false,
                                    is_move_param: false,
                                    decl_span: *span,
                                },
                            );
                        }
                    }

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
                            for &(_, _, bvid, _) in &tuple_entries {
                                next_header.mark_init(bvid);
                            }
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
                for &(_, _, bvid, _) in &tuple_entries {
                    self.expr_borrows.iter_sources.remove(&bvid);
                }

                let mut exit_states = Vec::new();
                if entry_reach {
                    let mut s = header_init;
                    s.retain_below(base_locals);
                    exit_states.push(s);
                }
                for mut brk in final_breaks {
                    brk.retain_below(base_locals);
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
                    tuple_bindings,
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
                    (Type::Unit, Some(e)) if matches!(&e.kind, ExprKind::TupleLit(es) if es.is_empty()) => {
                        None
                    }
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
            _ => unreachable!("non-control stmt"),
        }
    }
}
