use super::super::*;

#[inline(never)]
pub(super) fn pass1_step<'a>(
    mid: ModuleId,
    graph: &'a LoadedGraph,
    struct_decls: &[(StructId, ModuleId, &'a StructDecl)],
    scopes: &mut [ModScope],
    checker: &mut Checker<'a>,
    pending_top_funcs: &mut Vec<PendingTopFunc<'a>>,
    pending_methods: &mut Vec<PendingMethod<'a>>,
) -> Result<(), CompileError> {
    let lmod = &graph.modules[mid.0];
    // 1a. Embedded methods inside non-generic structs declared in `mid`.
    for &(sid, smid, st_decl) in struct_decls {
        if smid != mid {
            continue;
        }
        checker.concrete_struct_decls.insert(sid, (smid, st_decl));
        let self_ty = Type::Struct(sid);
        for (m_idx, m) in st_decl.methods.iter().enumerate() {
            if checker.types.structs[sid.0]
                .fields
                .iter()
                .any(|f| f.name == m.name)
            {
                return Err(CompileError::new(
                    m.span,
                    format!(
                        "method '{}' conflicts with field '{}' on struct '{}'",
                        m.name, m.name, st_decl.name
                    ),
                ));
            }
            if checker.methods.contains_key(&(self_ty, m.name.clone()))
                || checker
                    .static_methods
                    .contains_key(&(self_ty, m.name.clone()))
                || checker
                    .concrete_generic_methods
                    .contains_key(&(sid, m.name.clone()))
            {
                return Err(CompileError::new(
                    m.span,
                    format!("duplicate method '{}' on struct '{}'", m.name, st_decl.name),
                ));
            }
            if !m.generics.is_empty() {
                if m.name == "drop" {
                    return Err(CompileError::new(
                        m.span,
                        "destructor `drop` cannot declare method-level generic parameters",
                    ));
                }
                validate_generic_params(&m.generics, &[], mid, scopes, checker)?;
                checker
                    .concrete_generic_methods
                    .insert((sid, m.name.clone()), m_idx);
                continue;
            }
            let sig = checker.register_method_sig(
                mid,
                scopes,
                self_ty,
                &st_decl.name,
                m,
                "__m",
                &SubstEnv::empty(),
                0,
            )?;
            if m.name == "drop" {
                if m.self_param != Some(SelfParam::Var)
                    || !m.params.is_empty()
                    || sig.return_type != Type::Unit
                {
                    return Err(CompileError::new(
                        m.span,
                        "destructor `drop` must have exact signature `func drop(var self) -> unit`",
                    ));
                }
                checker.types.structs[sid.0].drop_fn = Some(sig.id.0);
            }
            let id = sig.id;
            if m.self_param.is_some() {
                checker
                    .methods
                    .insert((self_ty, m.name.clone()), sig.clone());
            } else {
                checker
                    .static_methods
                    .insert((self_ty, m.name.clone()), sig.clone());
            }
            pending_methods.push(PendingMethod {
                mod_id: mid,
                id,
                sig,
                decl: m,
            });
        }
    }

    // 1b. Module top-level functions & extension methods (concrete & generic).
    for item in &lmod.program.items {
        if let TopItem::Func(decl) = item {
            if let Some(recv_tr) = &decl.receiver {
                if decl.name == "drop" {
                    return Err(CompileError::new(
                        decl.span,
                        "`drop` destructors must be declared directly inside `struct` definitions",
                    ));
                }
                if decl.generics.is_empty() {
                    let recv_ty =
                        resolve_type(recv_tr, mid, scopes, checker, &SubstEnv::empty(), true, 0)?;
                    if recv_ty == Type::Unit {
                        return Err(CompileError::new(
                            decl.span,
                            "cannot define extension method on `unit`",
                        ));
                    }
                    if let Type::Struct(sid) = recv_ty {
                        if checker.types.structs[sid.0]
                            .fields
                            .iter()
                            .any(|f| f.name == decl.name)
                        {
                            return Err(CompileError::new(
                                decl.span,
                                format!(
                                    "extension method '{}' conflicts with field on struct '{}'",
                                    decl.name,
                                    checker.types.type_name(recv_ty)
                                ),
                            ));
                        }
                        if checker.methods.contains_key(&(recv_ty, decl.name.clone()))
                            || checker
                                .static_methods
                                .contains_key(&(recv_ty, decl.name.clone()))
                            || checker
                                .concrete_generic_methods
                                .contains_key(&(sid, decl.name.clone()))
                        {
                            return Err(CompileError::new(
                                decl.span,
                                format!(
                                    "extension method '{}.{}' conflicts with inherent method on `{}`",
                                    checker.types.type_name(recv_ty),
                                    decl.name,
                                    checker.types.type_name(recv_ty)
                                ),
                            ));
                        }
                    }
                    if scopes[mid.0]
                        .own_ext_methods
                        .contains_key(&(recv_ty, decl.name.clone()))
                    {
                        return Err(CompileError::new(
                            decl.span,
                            format!(
                                "duplicate extension method '{}.{}'",
                                checker.types.type_name(recv_ty),
                                decl.name
                            ),
                        ));
                    }
                    let recv_disp = sanitize_symbol(&checker.types.type_name(recv_ty));
                    let sig = checker.register_method_sig(
                        mid,
                        scopes,
                        recv_ty,
                        &recv_disp,
                        decl,
                        "__ext",
                        &SubstEnv::empty(),
                        0,
                    )?;
                    let id = sig.id;
                    scopes[mid.0]
                        .own_ext_methods
                        .insert((recv_ty, decl.name.clone()), (sig.clone(), decl.is_pub));
                    scopes[mid.0]
                        .visible_ext_methods
                        .insert((recv_ty, decl.name.clone()), Binding::Unique(sig.clone()));
                    if decl.is_pub {
                        scopes[mid.0]
                            .export_ext_methods
                            .insert((recv_ty, decl.name.clone()), Binding::Unique(sig.clone()));
                    }
                    pending_methods.push(PendingMethod {
                        mod_id: mid,
                        id,
                        sig,
                        decl,
                    });
                } else {
                    validate_generic_params(&decl.generics, &[], mid, scopes, checker)?;
                    let target_key =
                        classify_ext_target(recv_tr, mid, scopes, checker, &decl.generics)?;
                    if let ExtTargetKey::GenericStruct(gsid) = target_key {
                        let st_decl = checker.generic_structs[gsid.0].1;
                        if st_decl.fields.iter().any(|f| f.name == decl.name) {
                            return Err(CompileError::new(
                                decl.span,
                                format!(
                                    "extension method '{}' conflicts with field on struct '{}'",
                                    decl.name, st_decl.name
                                ),
                            ));
                        }
                        if st_decl.methods.iter().any(|m| m.name == decl.name) {
                            return Err(CompileError::new(
                                decl.span,
                                format!(
                                    "extension method '{}.{}' conflicts with inherent method",
                                    st_decl.name, decl.name
                                ),
                            ));
                        }
                    }
                    let key = (target_key, decl.name.clone());
                    if scopes[mid.0].own_generic_exts.contains_key(&key) {
                        return Err(CompileError::new(
                            decl.span,
                            format!("duplicate generic extension method '{}'", decl.name),
                        ));
                    }
                    let gext_id = GenericExtId(checker.generic_exts.len());
                    checker.generic_exts.push((mid, decl));
                    scopes[mid.0]
                        .own_generic_exts
                        .insert(key.clone(), (gext_id, decl.is_pub));
                    scopes[mid.0]
                        .visible_generic_exts
                        .insert(key.clone(), Binding::Unique(gext_id));
                    if decl.is_pub {
                        scopes[mid.0]
                            .export_generic_exts
                            .insert(key, Binding::Unique(gext_id));
                    }
                }
            } else {
                if decl.self_param.is_some() {
                    return Err(CompileError::new(
                        decl.span,
                        "`self` parameter is only allowed in struct or extension methods",
                    ));
                }
                if mid != graph.entry_id && decl.name == "main" {
                    return Err(CompileError::new(
                        decl.span,
                        "only the entry file may define program entrypoint `main`",
                    ));
                }
                if scopes[mid.0].own_types.contains_key(&decl.name)
                    || scopes[mid.0].own_generic_types.contains_key(&decl.name)
                    || scopes[mid.0].own_funcs.contains_key(&decl.name)
                    || scopes[mid.0].own_generic_funcs.contains_key(&decl.name)
                    || scopes[mid.0].own_globals.contains_key(&decl.name)
                {
                    return Err(CompileError::new(
                        decl.span,
                        format!("duplicate top-level symbol '{}'", decl.name),
                    ));
                }
                if decl.generics.is_empty() {
                    let mut params = Vec::with_capacity(decl.params.len());
                    for p in &decl.params {
                        if p.name == "self" {
                            return Err(CompileError::new(
                                p.span,
                                "`self` parameter is only allowed in struct or extension methods",
                            ));
                        }
                        let ty =
                            resolve_type(&p.ty, mid, scopes, checker, &SubstEnv::empty(), true, 0)?;
                        params.push((
                            p.mode,
                            p.name.clone(),
                            param_type(&mut checker.types, p, ty),
                        ));
                    }
                    let ret_ty = resolve_type(
                        &decl.return_type,
                        mid,
                        scopes,
                        checker,
                        &SubstEnv::empty(),
                        true,
                        0,
                    )?;
                    let id = FuncId(checker.funcs.len());
                    let symbol = if mid == graph.entry_id {
                        decl.name.clone()
                    } else {
                        format!("m{}__{}", mid.0, decl.name)
                    };
                    let sig = FuncSig {
                        id,
                        owner_mod: mid.0,
                        is_pub: decl.is_pub,
                        symbol,
                        is_variadic: decl.params.last().is_some_and(|p| p.is_variadic),
                        params,
                        return_type: ret_ty,
                    };
                    checker.funcs.push(None);
                    scopes[mid.0]
                        .own_funcs
                        .insert(decl.name.clone(), (sig.clone(), decl.is_pub));
                    scopes[mid.0]
                        .visible_funcs
                        .insert(decl.name.clone(), Binding::Unique(sig.clone()));
                    if decl.is_pub {
                        scopes[mid.0]
                            .export_funcs
                            .insert(decl.name.clone(), Binding::Unique(sig.clone()));
                    }
                    pending_top_funcs.push(PendingTopFunc {
                        mod_id: mid,
                        id,
                        sig,
                        decl,
                    });
                } else {
                    if decl.name == "main" {
                        return Err(CompileError::new(
                            decl.span,
                            "entrypoint `main` cannot have generic parameters",
                        ));
                    }
                    for p in &decl.params {
                        if p.name == "self" {
                            return Err(CompileError::new(
                                p.span,
                                "`self` parameter is only allowed in struct or extension methods",
                            ));
                        }
                    }
                    validate_generic_params(&decl.generics, &[], mid, scopes, checker)?;
                    let gfid = GenericFuncId(checker.generic_funcs.len());
                    checker.generic_funcs.push((mid, decl));
                    scopes[mid.0]
                        .own_generic_funcs
                        .insert(decl.name.clone(), (gfid, decl.is_pub));
                    scopes[mid.0]
                        .visible_generic_funcs
                        .insert(decl.name.clone(), Binding::Unique(gfid));
                    if decl.is_pub {
                        scopes[mid.0]
                            .export_generic_funcs
                            .insert(decl.name.clone(), Binding::Unique(gfid));
                    }
                }
            }
        }
    }

    // 1c. Populate imported functions, generic functions, globals, and extension methods.
    let mut my_scope = scopes[mid.0].clone();
    for imp in &lmod.imports {
        let target_scope = &scopes[imp.target_mod.0];
        match &imp.kind {
            ResolvedUseKind::Module { .. } => {
                for ((ty, mname), binding) in &target_scope.export_ext_methods {
                    if let Binding::Unique(sig) = binding {
                        let msg = format!(
                            "ambiguous extension method '{mname}' on `{}`; imported from multiple modules",
                            checker.types.type_name(*ty)
                        );
                        insert_ext_binding(
                            &mut my_scope.visible_ext_methods,
                            (*ty, mname.clone()),
                            sig.clone(),
                            msg.clone(),
                        );
                        if imp.is_pub {
                            insert_ext_binding(
                                &mut my_scope.export_ext_methods,
                                (*ty, mname.clone()),
                                sig.clone(),
                                msg,
                            );
                        }
                    }
                }
                for ((tkey, mname), binding) in &target_scope.export_generic_exts {
                    if let Binding::Unique(geid) = binding {
                        let msg = format!(
                            "ambiguous generic extension method '{mname}'; imported from multiple modules"
                        );
                        insert_ext_binding(
                            &mut my_scope.visible_generic_exts,
                            (*tkey, mname.clone()),
                            *geid,
                            msg.clone(),
                        );
                        if imp.is_pub {
                            insert_ext_binding(
                                &mut my_scope.export_generic_exts,
                                (*tkey, mname.clone()),
                                *geid,
                                msg,
                            );
                        }
                    }
                }
            }
            ResolvedUseKind::Symbol { name, alias } => {
                import_single_value_or_ext(
                    &mut my_scope,
                    target_scope,
                    name,
                    alias.as_deref(),
                    imp.is_pub,
                    imp.span,
                    &checker.types,
                )?;
            }
            ResolvedUseKind::Group(items) => {
                for it in items {
                    import_single_value_or_ext(
                        &mut my_scope,
                        target_scope,
                        &it.name,
                        it.alias.as_deref(),
                        imp.is_pub,
                        it.span,
                        &checker.types,
                    )?;
                }
            }
            ResolvedUseKind::Glob => {
                for (fname, binding) in &target_scope.export_funcs {
                    if let Binding::Unique(sig) = binding
                        && !my_scope.own_funcs.contains_key(fname)
                        && !my_scope.own_generic_funcs.contains_key(fname)
                        && !my_scope.own_globals.contains_key(fname)
                    {
                        let msg = format!(
                            "ambiguous imported function '{fname}'; use qualified path or `as` alias"
                        );
                        insert_binding(
                            &mut my_scope.visible_funcs,
                            fname.clone(),
                            sig.clone(),
                            msg.clone(),
                        );
                        if imp.is_pub {
                            insert_binding(
                                &mut my_scope.export_funcs,
                                fname.clone(),
                                sig.clone(),
                                msg,
                            );
                        }
                    }
                }
                for (fname, binding) in &target_scope.export_generic_funcs {
                    if let Binding::Unique(gfid) = binding
                        && !my_scope.own_funcs.contains_key(fname)
                        && !my_scope.own_generic_funcs.contains_key(fname)
                        && !my_scope.own_globals.contains_key(fname)
                    {
                        let msg = format!(
                            "ambiguous imported generic function '{fname}'; use qualified path or `as` alias"
                        );
                        insert_binding(
                            &mut my_scope.visible_generic_funcs,
                            fname.clone(),
                            *gfid,
                            msg.clone(),
                        );
                        if imp.is_pub {
                            insert_binding(
                                &mut my_scope.export_generic_funcs,
                                fname.clone(),
                                *gfid,
                                msg,
                            );
                        }
                    }
                }
                for (gname, binding) in &target_scope.export_globals {
                    if let Binding::Unique(entry) = binding
                        && !my_scope.own_funcs.contains_key(gname)
                        && !my_scope.own_generic_funcs.contains_key(gname)
                        && !my_scope.own_globals.contains_key(gname)
                    {
                        let msg = format!(
                            "ambiguous imported global '{gname}'; use qualified path or `as` alias"
                        );
                        insert_binding(
                            &mut my_scope.visible_globals,
                            gname.clone(),
                            entry.clone(),
                            msg.clone(),
                        );
                        if imp.is_pub {
                            insert_binding(
                                &mut my_scope.export_globals,
                                gname.clone(),
                                entry.clone(),
                                msg,
                            );
                        }
                    }
                }
                for ((ty, mname), binding) in &target_scope.export_ext_methods {
                    if let Binding::Unique(sig) = binding {
                        let msg = format!(
                            "ambiguous extension method '{mname}' on `{}`; imported from multiple modules",
                            checker.types.type_name(*ty)
                        );
                        insert_ext_binding(
                            &mut my_scope.visible_ext_methods,
                            (*ty, mname.clone()),
                            sig.clone(),
                            msg.clone(),
                        );
                        if imp.is_pub {
                            insert_ext_binding(
                                &mut my_scope.export_ext_methods,
                                (*ty, mname.clone()),
                                sig.clone(),
                                msg,
                            );
                        }
                    }
                }
                for ((tkey, mname), binding) in &target_scope.export_generic_exts {
                    if let Binding::Unique(geid) = binding {
                        let msg = format!(
                            "ambiguous generic extension method '{mname}'; imported from multiple modules"
                        );
                        insert_ext_binding(
                            &mut my_scope.visible_generic_exts,
                            (*tkey, mname.clone()),
                            *geid,
                            msg.clone(),
                        );
                        if imp.is_pub {
                            insert_ext_binding(
                                &mut my_scope.export_generic_exts,
                                (*tkey, mname.clone()),
                                *geid,
                                msg,
                            );
                        }
                    }
                }
            }
        }
    }
    scopes[mid.0] = my_scope;

    // 1d. Register module globals in source order (dependencies already registered & initialized before `mid`).
    for item in &lmod.program.items {
        if let TopItem::Binding(bind) = item {
            if scopes[mid.0].own_types.contains_key(&bind.name)
                || scopes[mid.0].own_generic_types.contains_key(&bind.name)
                || scopes[mid.0].own_funcs.contains_key(&bind.name)
                || scopes[mid.0].own_generic_funcs.contains_key(&bind.name)
                || scopes[mid.0].own_globals.contains_key(&bind.name)
            {
                return Err(CompileError::new(
                    bind.span,
                    format!("duplicate top-level symbol '{}'", bind.name),
                ));
            }
            let ty = match &bind.ty {
                Some(tr) => resolve_type(tr, mid, scopes, checker, &SubstEnv::empty(), true, 0)?,
                None => {
                    return Err(CompileError::new(
                        bind.span,
                        "global declarations must specify an explicit type",
                    ));
                }
            };
            if ty == Type::Unit {
                return Err(CompileError::new(
                    bind.span,
                    "variables cannot have type `unit`",
                ));
            }
            if checker.types.is_move(ty) {
                return Err(CompileError::new(
                    bind.span,
                    "global variables cannot have non-Copy (Move/Drop) types in P3-A4a",
                ));
            }
            let typed_init = if bind.extern_link.is_some() {
                None
            } else {
                let init_expr = bind.init.as_ref().ok_or_else(|| {
                    CompileError::new(bind.span, "global variables must be initialized")
                })?;
                Some(checker.check_global_init(&scopes[mid.0], scopes, init_expr, ty)?)
            };
            let id = VarId(checker.globals.len());
            let entry = VarEntry {
                id,
                ty,
                is_var: bind.mutability == Mutability::Var,
                is_global: true,
                is_move_param: false,
                decl_span: bind.span,
            };
            scopes[mid.0]
                .own_globals
                .insert(bind.name.clone(), (entry.clone(), bind.is_pub));
            scopes[mid.0]
                .visible_globals
                .insert(bind.name.clone(), Binding::Unique(entry.clone()));
            if bind.is_pub {
                scopes[mid.0]
                    .export_globals
                    .insert(bind.name.clone(), Binding::Unique(entry));
            }
            let mir_name = if mid == graph.entry_id {
                bind.name.clone()
            } else {
                format!("m{}_{}", mid.0, bind.name)
            };
            checker.globals.push(TypedGlobal {
                id,
                name: mir_name,
                ty,
                is_var: bind.mutability == Mutability::Var,
                init: typed_init,
                extern_link: bind.extern_link.clone(),
                mod_id: Some(mid),
                span: bind.span,
            });
        }
    }
    Ok(())
}
