use super::super::*;
use super::ResolvedTopFuncSig;

impl<'ast> Checker<'ast> {
    #[inline(never)]
    pub(super) fn resolve_generic_top_func_sig(
        &mut self,
        def_mod: ModuleId,
        decl: &'ast FuncDecl,
        args: &[MonoArg],
        all_scopes: &[ModScope],
        depth: usize,
    ) -> Result<ResolvedTopFuncSig, CompileError> {
        let subst = build_subst_from_mono(&decl.generics, args, def_mod, all_scopes, self)?;
        let mut params = Vec::with_capacity(decl.params.len());
        for p in &decl.params {
            let ty = resolve_type(&p.ty, def_mod, all_scopes, self, &subst, true, depth + 1)?;
            params.push((p.mode, p.name.clone(), param_type(&mut self.types, p, ty)));
        }
        let ret_ty = resolve_type(
            &decl.return_type,
            def_mod,
            all_scopes,
            self,
            &subst,
            true,
            depth + 1,
        )?;
        Ok((params, ret_ty, subst))
    }

    pub(in crate::check) fn instantiate_top_func(
        &mut self,
        gfid: GenericFuncId,
        args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let key = FuncMonoKey::TopFunc(gfid, args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic function)",
            ));
        }
        let (def_mod, decl) = self.generic_funcs[gfid.0];
        let (params, ret_ty, subst) = self
            .resolve_generic_top_func_sig(def_mod, decl, &args, all_scopes, depth)
            .map_err(|e| self.attach_mod_err(def_mod, e))?;
        let id = FuncId(self.funcs.len());
        let symbol = format!(
            "m{}__{}__mono_{}",
            def_mod.0,
            sanitize_symbol(&decl.name),
            id.0
        );
        let sig = FuncSig {
            id,
            owner_mod: def_mod.0,
            is_pub: decl.is_pub,
            symbol,
            is_variadic: decl.params.last().is_some_and(|p| p.is_variadic),
            params,
            return_type: ret_ty,
        };
        self.funcs.push(None);
        self.func_mono_cache.insert(key, sig.clone());
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id,
            sig: sig.clone(),
            decl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::check) fn instantiate_struct_method(
        &mut self,
        gsid: GenericStructId,
        method_idx: usize,
        struct_args: &[MonoArg],
        method_args: Vec<MonoArg>,
        recv_sid: StructId,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let mut combined_args = struct_args.to_vec();
        combined_args.extend(method_args);
        let key = FuncMonoKey::StructMethod(gsid, method_idx, combined_args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic method)",
            ));
        }
        let (def_mod, st_decl) = self.generic_structs[gsid.0];
        let mdecl = &st_decl.methods[method_idx];
        let mut all_params = st_decl.generics.clone();
        all_params.extend(mdecl.generics.clone());
        let subst = build_subst_from_mono(&all_params, &combined_args, def_mod, all_scopes, self)?;
        let recv_ty = Type::Struct(recv_sid);
        let recv_disp = sanitize_symbol(&self.types.structs[recv_sid.0].name.clone());
        let sig = self.register_method_sig(
            def_mod,
            all_scopes,
            recv_ty,
            &recv_disp,
            mdecl,
            "__m",
            &subst,
            depth + 1,
        )?;
        self.func_mono_cache.insert(key, sig.clone());
        if mdecl.generics.is_empty() {
            if mdecl.self_param.is_some() {
                self.methods
                    .insert((recv_ty, mdecl.name.clone()), sig.clone());
            } else {
                self.static_methods
                    .insert((recv_ty, mdecl.name.clone()), sig.clone());
            }
        }
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id: sig.id,
            sig: sig.clone(),
            decl: mdecl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    pub(in crate::check) fn instantiate_concrete_struct_method(
        &mut self,
        recv_sid: StructId,
        method_idx: usize,
        method_args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let key = FuncMonoKey::ConcreteStructMethod(recv_sid, method_idx, method_args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic method)",
            ));
        }
        let (def_mod, st_decl) = self.concrete_struct_decls[&recv_sid];
        let mdecl = &st_decl.methods[method_idx];
        let subst =
            build_subst_from_mono(&mdecl.generics, &method_args, def_mod, all_scopes, self)?;
        let recv_ty = Type::Struct(recv_sid);
        let recv_disp = sanitize_symbol(&self.types.structs[recv_sid.0].name.clone());
        let sig = self.register_method_sig(
            def_mod,
            all_scopes,
            recv_ty,
            &recv_disp,
            mdecl,
            "__m",
            &subst,
            depth + 1,
        )?;
        self.func_mono_cache.insert(key, sig.clone());
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id: sig.id,
            sig: sig.clone(),
            decl: mdecl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    pub(in crate::check) fn instantiate_ext_method(
        &mut self,
        geid: GenericExtId,
        args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let key = FuncMonoKey::ExtMethod(geid, args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive extension method)",
            ));
        }
        let (def_mod, decl) = self.generic_exts[geid.0];
        let subst = build_subst_from_mono(&decl.generics, &args, def_mod, all_scopes, self)?;
        let recv_ty = resolve_type(
            decl.receiver.as_ref().expect("extension receiver"),
            def_mod,
            all_scopes,
            self,
            &subst,
            true,
            depth + 1,
        )?;
        let recv_disp = sanitize_symbol(&self.types.type_name(recv_ty));
        let sig = self.register_method_sig(
            def_mod,
            all_scopes,
            recv_ty,
            &recv_disp,
            decl,
            "__ext",
            &subst,
            depth + 1,
        )?;
        self.func_mono_cache.insert(key, sig.clone());
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id: sig.id,
            sig: sig.clone(),
            decl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::check) fn register_method_sig(
        &mut self,
        cur_mod: ModuleId,
        all_scopes: &[ModScope],
        recv_ty: Type,
        recv_name: &str,
        decl: &FuncDecl,
        prefix: &str,
        subst: &SubstEnv,
        depth: usize,
    ) -> Result<FuncSig, CompileError> {
        let mut method_env = subst.clone();
        method_env.types.insert("Self".into(), recv_ty);
        let subst = &method_env;
        let mut params =
            Vec::with_capacity(decl.params.len() + usize::from(decl.self_param.is_some()));
        if let Some(sp) = decl.self_param {
            let smode = match sp {
                SelfParam::Val => ParamMode::Val,
                SelfParam::Var => ParamMode::Var,
                SelfParam::Move => ParamMode::Move,
            };
            params.push((smode, "self".to_string(), recv_ty));
        }
        for p in &decl.params {
            if p.name == "self" {
                return Err(CompileError::new(
                    p.span,
                    "method receiver `self` must be the first parameter",
                ));
            }
            let ty = resolve_type(&p.ty, cur_mod, all_scopes, self, subst, true, depth)?;
            params.push((p.mode, p.name.clone(), param_type(&mut self.types, p, ty)));
        }
        let ret_ty = resolve_type(
            &decl.return_type,
            cur_mod,
            all_scopes,
            self,
            subst,
            true,
            depth,
        )?;
        let id = FuncId(self.funcs.len());
        let symbol = format!(
            "m{}_{prefix}_{recv_name}__{}__{}",
            cur_mod.0, decl.name, id.0
        );
        let sig = FuncSig {
            id,
            owner_mod: cur_mod.0,
            is_pub: decl.is_pub,
            symbol,
            is_variadic: decl.params.last().is_some_and(|p| p.is_variadic),
            params,
            return_type: ret_ty,
        };
        self.funcs.push(None);
        self.method_targets.insert(id, recv_ty);
        Ok(sig)
    }

    pub(in crate::check) fn check_global_init(
        &mut self,
        scope: &ModScope,
        all_scopes: &[ModScope],
        expr: &Expr,
        target: Type,
    ) -> Result<TypedExpr, CompileError> {
        let mut fn_ctx = FnChecker {
            init: InitState::with_globals(self.global_borrows.clone()),
            checker: self,
            scope,
            all_scopes,
            local_scopes: vec![HashMap::new()],
            func_scopes: vec![HashMap::new()],
            block_owned_stack: vec![Vec::new()],
            locals: Vec::new(),
            return_type: Type::Unit,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: true,
            in_unsafe: false,
            active_borrows: Vec::new(),
            expr_borrows: Box::default(),
            symbol_prefix: "__global".to_string(),
            subst: SubstEnv::empty(),
            mono_depth: 0,
            local_func_cache: HashMap::new(),
            var_decl_spans: HashMap::new(),
            move_spans: HashMap::new(),
        };
        let checked = fn_ctx
            .check_expr_ctx(expr, Some(target), true)
            .map_err(|e| fn_ctx.checker.attach_mod_err(ModuleId(scope.mod_id), e))?;
        let origins = fn_ctx.expr_origins(&checked);
        fn_ctx
            .validate_escape(&origins, 0, expr.span)
            .map_err(|e| fn_ctx.checker.attach_mod_err(ModuleId(scope.mod_id), e))?;
        if !origins.is_empty() {
            let id = VarId(fn_ctx.checker.globals.len());
            Rc::make_mut(&mut fn_ctx.checker.global_borrows)
                .var_borrows
                .insert((id, true).into(), origins);
        }
        debug_assert!(fn_ctx.locals.is_empty());
        fn_ctx
            .coerce_to(checked, target, expr.span)
            .map_err(|e| fn_ctx.checker.attach_mod_err(ModuleId(scope.mod_id), e))
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::check) fn check_func_body(
        &mut self,
        scope: &ModScope,
        all_scopes: &[ModScope],
        id: FuncId,
        sig: &FuncSig,
        decl: &FuncDecl,
        outer_funcs: &[HashMap<String, FuncSig>],
        subst: SubstEnv,
        mono_depth: usize,
    ) -> Result<(), CompileError> {
        let mut subst = subst;
        if let Some(&ty) = self.method_targets.get(&id) {
            subst.types.insert("Self".into(), ty);
        }

        let mut func_scopes = outer_funcs.to_vec();
        func_scopes.push(HashMap::new());
        let mut fn_ctx = FnChecker {
            init: InitState::with_globals(self.global_borrows.clone()),
            checker: self,
            scope,
            all_scopes,
            local_scopes: vec![HashMap::new()],
            func_scopes,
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
            subst,
            mono_depth,
            local_func_cache: HashMap::new(),
            var_decl_spans: HashMap::new(),
            move_spans: HashMap::new(),
        };

        let mut param_ids = Vec::with_capacity(sig.params.len());
        let mod_id = ModuleId(scope.mod_id);
        for (pmode, pname, pty) in &sig.params {
            if *pty == Type::Unit {
                return Err(self.attach_mod_err(
                    mod_id,
                    CompileError::new(decl.span, "parameters cannot have type `unit`"),
                ));
            }
            if fn_ctx.local_scopes[0].contains_key(pname) {
                return Err(self.attach_mod_err(
                    mod_id,
                    CompileError::new(decl.span, format!("duplicate parameter '{pname}'")),
                ));
            }
            let pid = VarId(fn_ctx.locals.len());
            let is_var = *pmode == ParamMode::Var;
            let is_move_param = *pmode == ParamMode::Move;
            fn_ctx.locals.push(TypedVar {
                id: pid,
                name: pname.clone(),
                ty: *pty,
                is_var,
                is_param: true,
                is_move_param,
                is_borrowed_ptr: false,
            });
            fn_ctx.var_decl_spans.insert(pid, decl.span);
            fn_ctx.local_scopes[0].insert(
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
            fn_ctx.register_param_borrows(pid, *pty);
            fn_ctx.init.mark_init(pid);
            param_ids.push(pid);
        }

        let typed_body = if decl.extern_link.is_some() {
            TypedBlock {
                owned_locals: Vec::new(),
                stmts: Vec::new(),
            }
        } else {
            let typed_body = fn_ctx
                .check_block(&decl.body)
                .map_err(|e| fn_ctx.checker.attach_mod_err(mod_id, e))?;
            let always_returns = !fn_ctx.reachable;
            if sig.return_type != Type::Unit && !always_returns {
                return Err(self.attach_mod_err(
                    mod_id,
                    CompileError::new(
                        decl.span,
                        format!(
                            "function '{}' must explicitly `return` on all control-flow paths",
                            decl.name
                        ),
                    ),
                ));
            }
            fn_ctx.finish_var_param_clears(id);
            fn_ctx.finish_global_returns(id);
            typed_body
        };
        let locals = std::mem::take(&mut fn_ctx.locals);
        self.funcs[id.0] = Some(TypedFunc {
            id,
            symbol: sig.symbol.clone(),
            params: param_ids,
            return_type: sig.return_type,
            locals,
            body: typed_body,
            extern_link: decl.extern_link.clone(),
            mod_id: Some(mod_id),
            span: decl.span,
            source_file: self
                .module_sources
                .get(scope.mod_id)
                .map(|(p, _)| p.clone()),
        });
        Ok(())
    }
}
