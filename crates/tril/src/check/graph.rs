//! Submodule extracted from check.rs.

use super::*;

pub fn check_loaded_graph(graph: &LoadedGraph) -> Result<TypedProgram, CompileError> {
    check_loaded_graph_with_kind(graph, CompileKind::Bin)
}

pub fn check_loaded_graph_with_kind(
    graph: &LoadedGraph,
    kind: CompileKind,
) -> Result<TypedProgram, CompileError> {
    let mut scopes: Vec<ModScope> = graph
        .modules
        .iter()
        .map(|m| ModScope {
            mod_id: m.id.0,
            ..ModScope::default()
        })
        .collect();
    let from = builtin_from();
    let display = builtin_display();
    let mut checker = Checker::new();
    checker.module_sources = graph
        .modules
        .iter()
        .map(|m| (m.file_path.clone(), m.source.clone()))
        .collect();
    let display_id = checker.new_iface(
        graph.entry_id,
        &display,
        SubstEnv::empty(),
        display.name.clone(),
    );
    debug_assert_eq!(display_id, DISPLAY);
    checker.generic_ifaces.push((graph.entry_id, &from));

    for scope in &mut scopes {
        scope.visible_types.insert(
            "Error".into(),
            Binding::Unique(Type::Struct(checker.types.error_struct)),
        );
    }
    // Pass 0a: Register composite type names & generic type templates per module in topological order,
    // and populate type & submodule imports (`use` / `pub use`).
    let mut struct_decls: Vec<(StructId, ModuleId, &StructDecl)> = Vec::new();
    let mut enum_decls: Vec<(EnumId, ModuleId, &EnumDecl)> = Vec::new();

    #[inline(never)]
    fn pass0a_step<'a>(
        mid: ModuleId,
        graph: &'a LoadedGraph,
        scopes: &mut [ModScope],
        checker: &mut Checker<'a>,
        struct_decls: &mut Vec<(StructId, ModuleId, &'a StructDecl)>,
        enum_decls: &mut Vec<(EnumId, ModuleId, &'a EnumDecl)>,
        display_id: IfaceId,
    ) -> Result<(), CompileError> {
        let lmod = &graph.modules[mid.0];
        for item in &lmod.program.items {
            match item {
                TopItem::Struct(decl) => {
                    if scopes[mid.0].own_types.contains_key(&decl.name)
                        || scopes[mid.0].own_generic_types.contains_key(&decl.name)
                        || is_reserved_type_name(&decl.name)
                    {
                        return Err(CompileError::new(
                            decl.span,
                            format!("duplicate or reserved type name '{}'", decl.name),
                        ));
                    }
                    if decl.fields.is_empty() {
                        return Err(CompileError::new(
                            decl.span,
                            format!("struct '{}' must declare at least one field", decl.name),
                        ));
                    }
                    if decl.generics.is_empty() {
                        let sid = StructId(checker.types.structs.len());
                        let ty = Type::Struct(sid);
                        scopes[mid.0]
                            .own_types
                            .insert(decl.name.clone(), (ty, decl.is_pub));
                        scopes[mid.0]
                            .visible_types
                            .insert(decl.name.clone(), Binding::Unique(ty));
                        if decl.is_pub {
                            scopes[mid.0]
                                .export_types
                                .insert(decl.name.clone(), Binding::Unique(ty));
                        }
                        checker.types.structs.push(StructDef {
                            id: sid,
                            owner_mod: mid.0,
                            is_pub: decl.is_pub,
                            name: decl.name.clone(),
                            fields: Vec::new(),
                            width_trits: 0,
                            drop_fn: None,
                        });
                        checker.pending_layout_structs.push((sid, decl.span));
                        struct_decls.push((sid, mid, decl));
                    } else {
                        validate_generic_params(&decl.generics, &[], mid, scopes, checker)?;
                        let mut seen_fields: HashMap<&str, Span> = HashMap::new();
                        for f in &decl.fields {
                            if let Some(&prev_span) = seen_fields.get(f.name.as_str()) {
                                return Err(CompileError::new(
                                    f.span,
                                    format!(
                                        "duplicate field '{}' in struct '{}'",
                                        f.name, decl.name
                                    ),
                                )
                                .with_note(
                                    prev_span,
                                    format!("previous field '{}' declared here", f.name),
                                ));
                            }
                            seen_fields.insert(f.name.as_str(), f.span);
                        }
                        let mut seen_methods = HashSet::new();
                        for m in &decl.methods {
                            if seen_fields.contains_key(m.name.as_str()) {
                                return Err(CompileError::new(
                                    m.span,
                                    format!(
                                        "method '{}' conflicts with field '{}' on struct '{}'",
                                        m.name, m.name, decl.name
                                    ),
                                ));
                            }
                            if !seen_methods.insert(m.name.as_str()) {
                                return Err(CompileError::new(
                                    m.span,
                                    format!(
                                        "duplicate method '{}' on struct '{}'",
                                        m.name, decl.name
                                    ),
                                ));
                            }
                            if m.name == "drop" && !m.generics.is_empty() {
                                return Err(CompileError::new(
                                    m.span,
                                    "destructor `drop` cannot declare method-level generic parameters",
                                ));
                            }
                            if !m.generics.is_empty() {
                                validate_generic_params(
                                    &m.generics,
                                    &decl.generics,
                                    mid,
                                    scopes,
                                    checker,
                                )?;
                            }
                        }
                        let gsid = GenericStructId(checker.generic_structs.len());
                        checker.generic_structs.push((mid, decl));
                        let tpl = GenericTypeTemplate::Struct(gsid);
                        scopes[mid.0]
                            .own_generic_types
                            .insert(decl.name.clone(), (tpl, decl.is_pub));
                        scopes[mid.0]
                            .visible_generic_types
                            .insert(decl.name.clone(), Binding::Unique(tpl));
                        if decl.is_pub {
                            scopes[mid.0]
                                .export_generic_types
                                .insert(decl.name.clone(), Binding::Unique(tpl));
                        }
                    }
                }
                TopItem::Enum(decl) => {
                    if scopes[mid.0].own_types.contains_key(&decl.name)
                        || scopes[mid.0].own_generic_types.contains_key(&decl.name)
                        || is_reserved_type_name(&decl.name)
                    {
                        return Err(CompileError::new(
                            decl.span,
                            format!("duplicate or reserved type name '{}'", decl.name),
                        ));
                    }
                    let Some((tag_ty, tag_base)) = TypeRegistry::enum_tag_spec(decl.variants.len())
                    else {
                        return Err(CompileError::new(
                            decl.span,
                            format!("enum '{}' must declare at least one variant", decl.name),
                        ));
                    };
                    let mut seen_v = HashSet::new();
                    for vdecl in &decl.variants {
                        if !seen_v.insert(vdecl.name.as_str()) {
                            return Err(CompileError::new(
                                vdecl.span,
                                format!(
                                    "duplicate variant '{}' in enum '{}'",
                                    vdecl.name, decl.name
                                ),
                            ));
                        }
                    }
                    if decl.generics.is_empty() {
                        let eid = EnumId(checker.types.enums.len());
                        let ty = Type::Enum(eid);
                        scopes[mid.0]
                            .own_types
                            .insert(decl.name.clone(), (ty, decl.is_pub));
                        scopes[mid.0]
                            .visible_types
                            .insert(decl.name.clone(), Binding::Unique(ty));
                        if decl.is_pub {
                            scopes[mid.0]
                                .export_types
                                .insert(decl.name.clone(), Binding::Unique(ty));
                        }
                        let mut vdefs = Vec::with_capacity(decl.variants.len());
                        for (vidx, vdecl) in decl.variants.iter().enumerate() {
                            vdefs.push(EnumVariantDef {
                                name: vdecl.name.clone(),
                                tag_value: tag_base + vidx as i64,
                                fields: Vec::new(),
                                payload_width_trits: 0,
                            });
                        }
                        let tag_w = tag_ty.width_trits();
                        checker.types.enums.push(EnumDef {
                            id: eid,
                            owner_mod: mid.0,
                            is_pub: decl.is_pub,
                            name: decl.name.clone(),
                            tag_ty,
                            payload_offset_trits: tag_w,
                            max_payload_width_trits: 0,
                            width_trits: tag_w,
                            variants: vdefs,
                        });
                        checker.pending_layout_enums.push((eid, decl.span));
                        enum_decls.push((eid, mid, decl));
                    } else {
                        validate_generic_params(&decl.generics, &[], mid, scopes, checker)?;
                        for vdecl in &decl.variants {
                            let mut seen_vf: HashMap<&str, Span> = HashMap::new();
                            for f in &vdecl.fields {
                                if let Some(&prev_span) = seen_vf.get(f.name.as_str()) {
                                    return Err(CompileError::new(
                                        f.span,
                                        format!(
                                            "duplicate field '{}' in variant '{}.{}'",
                                            f.name, decl.name, vdecl.name
                                        ),
                                    )
                                    .with_note(
                                        prev_span,
                                        format!("previous field '{}' declared here", f.name),
                                    ));
                                }
                                seen_vf.insert(f.name.as_str(), f.span);
                            }
                        }
                        let geid = GenericEnumId(checker.generic_enums.len());
                        checker.generic_enums.push((mid, decl));
                        let tpl = GenericTypeTemplate::Enum(geid);
                        scopes[mid.0]
                            .own_generic_types
                            .insert(decl.name.clone(), (tpl, decl.is_pub));
                        scopes[mid.0]
                            .visible_generic_types
                            .insert(decl.name.clone(), Binding::Unique(tpl));
                        if decl.is_pub {
                            scopes[mid.0]
                                .export_generic_types
                                .insert(decl.name.clone(), Binding::Unique(tpl));
                        }
                    }
                }
                TopItem::Interface(decl) => {
                    checker.register_iface(mid, &mut scopes[mid.0], decl)?;
                }
                TopItem::Extend(_) | TopItem::Use(_) | TopItem::Func(_) | TopItem::Binding(_) => {}
            }
        }

        // Import types, generic type templates & module bindings from dependency modules.
        let mut my_scope = scopes[mid.0].clone();
        for imp in &lmod.imports {
            let target_scope = &scopes[imp.target_mod.0];
            match &imp.kind {
                ResolvedUseKind::Module {
                    full_path,
                    short_name,
                    alias,
                } => {
                    my_scope
                        .imported_full_mods
                        .insert(full_path.clone(), imp.target_mod);
                    let bind_name = alias.as_deref().unwrap_or(short_name).to_string();
                    let msg = format!(
                        "ambiguous module name '{bind_name}'; use full qualified path or `as` alias"
                    );
                    insert_binding(
                        &mut my_scope.visible_modules,
                        bind_name.clone(),
                        imp.target_mod,
                        msg.clone(),
                    );
                    if imp.is_pub {
                        insert_binding(
                            &mut my_scope.export_modules,
                            bind_name,
                            imp.target_mod,
                            msg,
                        );
                    }
                }
                ResolvedUseKind::Symbol { name, alias } => {
                    import_type_symbol(
                        &mut my_scope,
                        target_scope,
                        name,
                        alias.as_deref(),
                        imp.is_pub,
                        imp.span,
                    )?;
                }
                ResolvedUseKind::Group(items) => {
                    for it in items {
                        import_type_symbol(
                            &mut my_scope,
                            target_scope,
                            &it.name,
                            it.alias.as_deref(),
                            imp.is_pub,
                            it.span,
                        )?;
                    }
                }
                ResolvedUseKind::Glob => {
                    for (tname, binding) in &target_scope.export_types {
                        if let Binding::Unique(ty) = binding {
                            if !my_scope.own_types.contains_key(tname)
                                && !my_scope.own_generic_types.contains_key(tname)
                            {
                                let msg = format!(
                                    "ambiguous type '{tname}'; use qualified path or alias"
                                );
                                insert_binding(
                                    &mut my_scope.visible_types,
                                    tname.clone(),
                                    *ty,
                                    msg.clone(),
                                );
                                if imp.is_pub {
                                    insert_binding(
                                        &mut my_scope.export_types,
                                        tname.clone(),
                                        *ty,
                                        msg,
                                    );
                                }
                            }
                        }
                    }
                    for (tname, binding) in &target_scope.export_generic_types {
                        if let Binding::Unique(tpl) = binding {
                            if !my_scope.own_types.contains_key(tname)
                                && !my_scope.own_generic_types.contains_key(tname)
                            {
                                let msg = format!(
                                    "ambiguous generic type '{tname}'; use qualified path or alias"
                                );
                                insert_binding(
                                    &mut my_scope.visible_generic_types,
                                    tname.clone(),
                                    *tpl,
                                    msg.clone(),
                                );
                                if imp.is_pub {
                                    insert_binding(
                                        &mut my_scope.export_generic_types,
                                        tname.clone(),
                                        *tpl,
                                        msg,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        for (name, concrete) in &mut my_scope.visible_types {
            if let Some(generic) = my_scope.visible_generic_types.get_mut(name) {
                let msg = format!("ambiguous type '{name}'; use qualified path or alias");
                *concrete = Binding::Ambiguous(msg.clone());
                *generic = Binding::Ambiguous(msg.clone());
                if let Some(binding) = my_scope.export_types.get_mut(name) {
                    *binding = Binding::Ambiguous(msg.clone());
                }
                if let Some(binding) = my_scope.export_generic_types.get_mut(name) {
                    *binding = Binding::Ambiguous(msg);
                }
            }
        }
        if !my_scope.visible_types.contains_key("From") {
            my_scope
                .visible_generic_types
                .entry("From".into())
                .or_insert(Binding::Unique(GenericTypeTemplate::Interface(
                    GenericIfaceId(0),
                )));
        }
        if !my_scope.visible_generic_types.contains_key("Display") {
            my_scope
                .visible_types
                .entry("Display".into())
                .or_insert(Binding::Unique(Type::IfaceView(display_id, false)));
        }
        scopes[mid.0] = my_scope;
        Ok(())
    }

    for &mid in &graph.topo_order {
        pass0a_step(
            mid,
            graph,
            &mut scopes,
            &mut checker,
            &mut struct_decls,
            &mut enum_decls,
            display_id,
        )
        .map_err(|e| checker.attach_mod_err(mid, e))?;
    }

    for module in &graph.modules {
        validate_decl_bounds(&module.program, module.id, &scopes, &mut checker)
            .map_err(|e| checker.attach_mod_err(module.id, e))?;
    }
    for index in 0..checker.iface_decls.len() {
        let iface_mod = checker.iface_decls[index].0;
        checker
            .populate_iface(IfaceId(index), &scopes, 0)
            .map_err(|e| checker.attach_mod_err(iface_mod, e))?;
    }

    #[inline(never)]
    fn pass0b_struct_step(
        sid: StructId,
        mid: ModuleId,
        decl: &StructDecl,
        scopes: &[ModScope],
        checker: &mut Checker<'_>,
    ) -> Result<(), CompileError> {
        let mut seen_fields: HashMap<&str, Span> = HashMap::new();
        let mut fdefs = Vec::with_capacity(decl.fields.len());
        for f in &decl.fields {
            if let Some(&prev_span) = seen_fields.get(f.name.as_str()) {
                return Err(CompileError::new(
                    f.span,
                    format!("duplicate field '{}' in struct '{}'", f.name, decl.name),
                )
                .with_note(
                    prev_span,
                    format!("previous field '{}' declared here", f.name),
                ));
            }
            seen_fields.insert(f.name.as_str(), f.span);
            let fty = resolve_type(&f.ty, mid, scopes, checker, &SubstEnv::empty(), false, 0)?;
            if fty == Type::Unit {
                return Err(CompileError::new(
                    f.span,
                    "struct fields cannot have type `unit`",
                ));
            }
            fdefs.push(FieldDef {
                is_pub: f.is_pub,
                name: f.name.clone(),
                ty: fty,
                is_var: f.mutability == Mutability::Var,
                offset_trits: 0,
                width_trits: 0,
            });
        }
        checker.types.structs[sid.0].fields = fdefs;
        Ok(())
    }

    #[inline(never)]
    fn pass0b_enum_step(
        eid: EnumId,
        mid: ModuleId,
        decl: &EnumDecl,
        scopes: &[ModScope],
        checker: &mut Checker<'_>,
    ) -> Result<(), CompileError> {
        for (vidx, vdecl) in decl.variants.iter().enumerate() {
            let mut seen_vf: HashMap<&str, Span> = HashMap::new();
            let mut vfdefs = Vec::with_capacity(vdecl.fields.len());
            for f in &vdecl.fields {
                if let Some(&prev_span) = seen_vf.get(f.name.as_str()) {
                    return Err(CompileError::new(
                        f.span,
                        format!(
                            "duplicate field '{}' in variant '{}.{}'",
                            f.name, decl.name, vdecl.name
                        ),
                    )
                    .with_note(
                        prev_span,
                        format!("previous field '{}' declared here", f.name),
                    ));
                }
                seen_vf.insert(f.name.as_str(), f.span);
                let fty = resolve_type(&f.ty, mid, scopes, checker, &SubstEnv::empty(), false, 0)?;
                if fty == Type::Unit {
                    return Err(CompileError::new(
                        f.span,
                        "enum payload fields cannot have type `unit`",
                    ));
                }
                vfdefs.push(FieldDef {
                    is_pub: true,
                    name: f.name.clone(),
                    ty: fty,
                    is_var: f.mutability == Mutability::Var,
                    offset_trits: 0,
                    width_trits: 0,
                });
            }
            checker.types.enums[eid.0].variants[vidx].fields = vfdefs;
        }
        Ok(())
    }

    const MAX_REPORTED_ERRORS: usize = 20;

    // Pass 0b: Resolve field types inside non-generic structs & enums using each defining module's scope.
    let mut pass0b_errors: Vec<CompileError> = Vec::new();
    for &(sid, mid, decl) in &struct_decls {
        if pass0b_errors.len() >= MAX_REPORTED_ERRORS {
            break;
        }
        if let Err(e) = pass0b_struct_step(sid, mid, decl, &scopes, &mut checker) {
            pass0b_errors.push(checker.attach_mod_err(mid, e));
        }
    }

    for &(eid, mid, decl) in &enum_decls {
        if pass0b_errors.len() >= MAX_REPORTED_ERRORS {
            break;
        }
        if let Err(e) = pass0b_enum_step(eid, mid, decl, &scopes, &mut checker) {
            pass0b_errors.push(checker.attach_mod_err(mid, e));
        }
    }
    if !pass0b_errors.is_empty() {
        let first = pass0b_errors.remove(0);
        return Err(first.with_related(pass0b_errors));
    }

    // Pass 0c: DFS value-containment cycle check & exact Trit layout computation.
    checker.finalize_pending_layouts()?;

    for &mid in &graph.topo_order {
        checker
            .register_impl_declarations(
                mid,
                &graph.modules[mid.0].program.items,
                &struct_decls,
                &enum_decls,
                &scopes,
            )
            .map_err(|e| checker.attach_mod_err(mid, e))?;
    }

    // Pass 1 (in topological order):
    // Import functions/extensions/globals, register concrete & generic functions/extensions,
    // and check & register globals in dependency order.
    let mut pending_top_funcs: Vec<PendingTopFunc<'_>> = Vec::new();
    let mut pending_methods: Vec<PendingMethod<'_>> = Vec::new();

    #[inline(never)]
    fn pass1_step<'a>(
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
                        let recv_ty = resolve_type(
                            recv_tr,
                            mid,
                            scopes,
                            checker,
                            &SubstEnv::empty(),
                            true,
                            0,
                        )?;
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
                            let ty = resolve_type(
                                &p.ty,
                                mid,
                                scopes,
                                checker,
                                &SubstEnv::empty(),
                                true,
                                0,
                            )?;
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
                        if let Binding::Unique(sig) = binding {
                            if !my_scope.own_funcs.contains_key(fname)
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
                    }
                    for (fname, binding) in &target_scope.export_generic_funcs {
                        if let Binding::Unique(gfid) = binding {
                            if !my_scope.own_funcs.contains_key(fname)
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
                    }
                    for (gname, binding) in &target_scope.export_globals {
                        if let Binding::Unique(entry) = binding {
                            if !my_scope.own_funcs.contains_key(gname)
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
                    Some(tr) => {
                        resolve_type(tr, mid, scopes, checker, &SubstEnv::empty(), true, 0)?
                    }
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
                let init_expr = bind.init.as_ref().ok_or_else(|| {
                    CompileError::new(bind.span, "global variables must be initialized")
                })?;
                let typed_init =
                    checker.check_global_init(&scopes[mid.0], scopes, init_expr, ty)?;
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
                    init: Some(typed_init),
                    span: bind.span,
                });
            }
        }
        Ok(())
    }

    for &mid in &graph.topo_order {
        pass1_step(
            mid,
            graph,
            &struct_decls,
            &mut scopes,
            &mut checker,
            &mut pending_top_funcs,
            &mut pending_methods,
        )
        .map_err(|e| checker.attach_mod_err(mid, e))?;
    }

    // Verify `main` entrypoint ONLY in `graph.entry_id` when compiling a binary target.
    let entry_scope = &scopes[graph.entry_id.0];
    let main_id = match kind {
        CompileKind::Bin => {
            if entry_scope.own_generic_funcs.contains_key("main") {
                return Err(checker.attach_mod_err(
                    graph.entry_id,
                    CompileError::new(
                        Span::default(),
                        "entrypoint `main` cannot declare generic parameters",
                    ),
                ));
            }
            let main_sig = entry_scope
                .own_funcs
                .get("main")
                .map(|(s, _)| s.clone())
                .ok_or_else(|| {
                    checker.attach_mod_err(
                        graph.entry_id,
                        CompileError::new(
                            Span::default(),
                            "missing entrypoint `func main() -> i27`",
                        ),
                    )
                })?;
            if !main_sig.params.is_empty()
                || (main_sig.return_type != Type::I27
                    && !matches!(main_sig.return_type, Type::Enum(id) if checker.types.result_types(id) == Some((Type::I27,Type::Struct(checker.types.error_struct)))))
            {
                return Err(checker.attach_mod_err(
                    graph.entry_id,
                    CompileError::new(
                        Span::default(),
                        "entrypoint must have signature `func main() -> i27` or `func main() -> Result<i27, Error>`",
                    ),
                ));
            }
            main_sig.id
        }
        CompileKind::Lib => FuncId(0),
    };

    // Pass 2: Check all concrete methods & top functions module-by-module in topological order,
    // then drain the monomorphization worklist until empty.
    let mut errors: Vec<CompileError> = Vec::new();
    for &mid in &graph.topo_order {
        for pm in pending_methods.iter().filter(|pm| pm.mod_id == mid) {
            if errors.len() >= MAX_REPORTED_ERRORS {
                break;
            }
            if let Err(e) = checker.check_func_body(
                &scopes[pm.mod_id.0],
                &scopes,
                pm.id,
                &pm.sig,
                pm.decl,
                &[],
                SubstEnv::empty(),
                0,
            ) {
                errors.push(e);
            }
        }
        for pf in pending_top_funcs.iter().filter(|pf| pf.mod_id == mid) {
            if errors.len() >= MAX_REPORTED_ERRORS {
                break;
            }
            if let Err(e) = checker.check_func_body(
                &scopes[pf.mod_id.0],
                &scopes,
                pf.id,
                &pf.sig,
                pf.decl,
                &[],
                SubstEnv::empty(),
                0,
            ) {
                errors.push(e);
            }
        }
    }
    while errors.len() < MAX_REPORTED_ERRORS {
        if let Err(e) = checker.check_pending_impls(&scopes) {
            errors.push(e);
            break;
        }
        let Some(job) = checker.mono_worklist.pop_front() else {
            break;
        };
        if let Err(e) = checker.check_func_body(
            &scopes[job.mod_id.0],
            &scopes,
            job.id,
            &job.sig,
            job.decl,
            &[],
            job.subst,
            job.mono_depth,
        ) {
            errors.push(e);
        }
    }

    if !errors.is_empty() {
        let first = errors.remove(0);
        return Err(first.with_related(errors));
    }

    let funcs: Vec<TypedFunc> = checker
        .funcs
        .into_iter()
        .map(|opt| opt.expect("every declared function checked"))
        .collect();

    verify_global_borrow_exclusivity(
        &funcs,
        &checker.globals,
        &checker.types,
        checker.global_view_checks,
    )?;

    Ok(TypedProgram {
        types: checker.types,
        globals: checker.globals,
        funcs,
        main_id,
        is_lib: kind == CompileKind::Lib,
    })
}
