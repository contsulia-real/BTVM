use super::super::*;

#[inline(never)]
pub(super) fn pass0a_step<'a>(
    mid: ModuleId,
    graph: &'a LoadedGraph,
    scopes: &mut [ModScope],
    checker: &mut Checker<'a>,
    struct_decls: &mut Vec<(StructId, ModuleId, &'a StructDecl)>,
    enum_decls: &mut Vec<(EnumId, ModuleId, &'a EnumDecl)>,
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
                        is_tuple: false,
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
                                format!("duplicate field '{}' in struct '{}'", f.name, decl.name),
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
                                format!("duplicate method '{}' on struct '{}'", m.name, decl.name),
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
                            format!("duplicate variant '{}' in enum '{}'", vdecl.name, decl.name),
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
                    if lmod.pkg_id == crate::module::STD_PKG
                        && lmod.path.as_slice() == ["std", "option"]
                        && decl.name == "Option"
                    {
                        checker.std_option_enum = Some(geid);
                    }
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
            TopItem::TypeAlias(decl) => {
                if scopes[mid.0].own_types.contains_key(&decl.name)
                    || scopes[mid.0].own_generic_types.contains_key(&decl.name)
                    || is_reserved_type_name(&decl.name)
                {
                    return Err(CompileError::new(
                        decl.span,
                        format!("duplicate or reserved type name '{}'", decl.name),
                    ));
                }
                if !decl.generics.is_empty() {
                    validate_generic_params(&decl.generics, &[], mid, scopes, checker)?;
                }
                let taid = TypeAliasId(checker.type_aliases.len());
                checker.type_aliases.push((mid, decl));
                let tpl = GenericTypeTemplate::TypeAlias(taid);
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
                    insert_binding(&mut my_scope.export_modules, bind_name, imp.target_mod, msg);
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
                    if let Binding::Unique(ty) = binding
                        && !my_scope.own_types.contains_key(tname)
                        && !my_scope.own_generic_types.contains_key(tname)
                    {
                        let msg = format!("ambiguous type '{tname}'; use qualified path or alias");
                        insert_binding(
                            &mut my_scope.visible_types,
                            tname.clone(),
                            *ty,
                            msg.clone(),
                        );
                        if imp.is_pub {
                            insert_binding(&mut my_scope.export_types, tname.clone(), *ty, msg);
                        }
                    }
                }
                for (tname, binding) in &target_scope.export_generic_types {
                    if let Binding::Unique(tpl) = binding
                        && !my_scope.own_types.contains_key(tname)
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
    if lmod.pkg_id == crate::module::STD_PKG {
        match lmod.path.as_slice() {
            [ns, sub] if ns == "std" && sub == "cmp" => {
                for (name, iface) in [("Eq", EQ), ("Ord", ORD), ("Hash", HASH)] {
                    let ty = Type::IfaceView(iface, false);
                    my_scope
                        .visible_types
                        .insert(name.to_string(), Binding::Unique(ty));
                    my_scope
                        .export_types
                        .insert(name.to_string(), Binding::Unique(ty));
                }
            }
            [ns, sub] if ns == "std" && sub == "ops" => {
                for (name, iface) in [
                    ("Add", ADD),
                    ("Sub", SUB),
                    ("Mul", MUL),
                    ("Div", DIV),
                    ("Mod", MOD),
                    ("Neg", NEG),
                ] {
                    let ty = Type::IfaceView(iface, false);
                    my_scope
                        .visible_types
                        .insert(name.to_string(), Binding::Unique(ty));
                    my_scope
                        .export_types
                        .insert(name.to_string(), Binding::Unique(ty));
                }
                for (name, gid) in [("Index", INDEX_GENERIC), ("IndexMut", INDEX_MUT_GENERIC)] {
                    let tpl = GenericTypeTemplate::Interface(gid);
                    my_scope
                        .visible_generic_types
                        .insert(name.to_string(), Binding::Unique(tpl));
                    my_scope
                        .export_generic_types
                        .insert(name.to_string(), Binding::Unique(tpl));
                }
            }
            _ => {}
        }
    }
    for (idx, name) in BUILTIN_GENERIC_IFACE_NAMES.iter().enumerate() {
        if !my_scope.visible_types.contains_key(*name) {
            my_scope
                .visible_generic_types
                .entry((*name).to_string())
                .or_insert(Binding::Unique(GenericTypeTemplate::Interface(
                    GenericIfaceId(idx),
                )));
        }
    }
    for (idx, name) in BUILTIN_CONCRETE_IFACE_NAMES.iter().enumerate() {
        if !my_scope.visible_generic_types.contains_key(*name) {
            my_scope
                .visible_types
                .entry((*name).to_string())
                .or_insert(Binding::Unique(Type::IfaceView(IfaceId(idx), false)));
        }
    }
    scopes[mid.0] = my_scope;
    Ok(())
}

#[inline(never)]
pub(super) fn pass0b_struct_step(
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
pub(super) fn pass0b_enum_step(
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
