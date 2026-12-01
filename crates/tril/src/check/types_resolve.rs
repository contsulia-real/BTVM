//! Submodule extracted from check.rs.

use super::*;

pub(super) fn import_type_symbol(
    my_scope: &mut ModScope,
    target_scope: &ModScope,
    name: &str,
    alias: Option<&str>,
    is_pub: bool,
    span: Span,
) -> Result<(), CompileError> {
    let bind_name = alias.unwrap_or(name).to_string();
    let check_conflict = || -> Result<(), CompileError> {
        if is_reserved_type_name(&bind_name) {
            return Err(CompileError::new(
                span,
                format!("imported alias '{bind_name}' conflicts with built-in type"),
            ));
        }
        if my_scope.own_types.contains_key(&bind_name)
            || my_scope.own_generic_types.contains_key(&bind_name)
        {
            return Err(CompileError::new(
                span,
                format!("imported type '{bind_name}' conflicts with local type declaration"),
            ));
        }
        Ok(())
    };
    if let Some(binding) = target_scope.export_types.get(name) {
        let ty = binding.resolve(span)?;
        check_conflict()?;
        let msg = format!("ambiguous type '{bind_name}'; use qualified path or alias");
        insert_binding(
            &mut my_scope.visible_types,
            bind_name.clone(),
            ty,
            msg.clone(),
        );
        if is_pub {
            insert_binding(&mut my_scope.export_types, bind_name, ty, msg);
        }
    } else if let Some(binding) = target_scope.export_generic_types.get(name) {
        let tpl = binding.resolve(span)?;
        check_conflict()?;
        let msg = format!("ambiguous generic type '{bind_name}'; use qualified path or alias");
        insert_binding(
            &mut my_scope.visible_generic_types,
            bind_name.clone(),
            tpl,
            msg.clone(),
        );
        if is_pub {
            insert_binding(&mut my_scope.export_generic_types, bind_name, tpl, msg);
        }
    }
    Ok(())
}

pub(super) fn import_single_value_or_ext(
    my_scope: &mut ModScope,
    target_scope: &ModScope,
    name: &str,
    alias: Option<&str>,
    is_pub: bool,
    span: Span,
    types: &TypeRegistry,
) -> Result<(), CompileError> {
    let bind_name = alias.unwrap_or(name).to_string();
    let mut matched = target_scope.export_types.contains_key(name)
        || target_scope.export_generic_types.contains_key(name);

    if let Some(binding) = target_scope.export_funcs.get(name) {
        matched = true;
        let sig = binding.resolve(span)?;
        if my_scope.own_funcs.contains_key(&bind_name)
            || my_scope.own_generic_funcs.contains_key(&bind_name)
            || my_scope.own_globals.contains_key(&bind_name)
        {
            return Err(CompileError::new(
                span,
                format!("imported symbol '{bind_name}' conflicts with local declaration"),
            ));
        }
        let msg = format!("ambiguous function '{bind_name}'; use qualified path or `as` alias");
        insert_binding(
            &mut my_scope.visible_funcs,
            bind_name.clone(),
            sig.clone(),
            msg.clone(),
        );
        if is_pub {
            insert_binding(&mut my_scope.export_funcs, bind_name.clone(), sig, msg);
        }
    }

    if let Some(binding) = target_scope.export_generic_funcs.get(name) {
        matched = true;
        let gfid = binding.resolve(span)?;
        if my_scope.own_funcs.contains_key(&bind_name)
            || my_scope.own_generic_funcs.contains_key(&bind_name)
            || my_scope.own_globals.contains_key(&bind_name)
        {
            return Err(CompileError::new(
                span,
                format!("imported symbol '{bind_name}' conflicts with local declaration"),
            ));
        }
        let msg =
            format!("ambiguous generic function '{bind_name}'; use qualified path or `as` alias");
        insert_binding(
            &mut my_scope.visible_generic_funcs,
            bind_name.clone(),
            gfid,
            msg.clone(),
        );
        if is_pub {
            insert_binding(
                &mut my_scope.export_generic_funcs,
                bind_name.clone(),
                gfid,
                msg,
            );
        }
    }

    if let Some(binding) = target_scope.export_globals.get(name) {
        matched = true;
        let entry = binding.resolve(span)?;
        if my_scope.own_funcs.contains_key(&bind_name)
            || my_scope.own_generic_funcs.contains_key(&bind_name)
            || my_scope.own_globals.contains_key(&bind_name)
        {
            return Err(CompileError::new(
                span,
                format!("imported symbol '{bind_name}' conflicts with local declaration"),
            ));
        }
        let msg = format!("ambiguous global '{bind_name}'; use qualified path or `as` alias");
        insert_binding(
            &mut my_scope.visible_globals,
            bind_name.clone(),
            entry.clone(),
            msg.clone(),
        );
        if is_pub {
            insert_binding(&mut my_scope.export_globals, bind_name.clone(), entry, msg);
        }
    }

    // Specific extension method import: `use a.b.m` enables exported extension methods named `m`.
    if alias.is_none() {
        for ((ty, mname), binding) in &target_scope.export_ext_methods {
            if mname == name {
                matched = true;
                let sig = binding.resolve(span)?;
                let msg = format!(
                    "ambiguous extension method '{mname}' on `{}`; imported from multiple modules",
                    types.type_name(*ty)
                );
                insert_ext_binding(
                    &mut my_scope.visible_ext_methods,
                    (*ty, mname.clone()),
                    sig.clone(),
                    msg.clone(),
                );
                if is_pub {
                    insert_ext_binding(
                        &mut my_scope.export_ext_methods,
                        (*ty, mname.clone()),
                        sig,
                        msg,
                    );
                }
            }
        }
        for ((tkey, mname), binding) in &target_scope.export_generic_exts {
            if mname == name {
                matched = true;
                let geid = binding.resolve(span)?;
                let msg = format!(
                    "ambiguous generic extension method '{mname}'; imported from multiple modules"
                );
                insert_ext_binding(
                    &mut my_scope.visible_generic_exts,
                    (*tkey, mname.clone()),
                    geid,
                    msg.clone(),
                );
                if is_pub {
                    insert_ext_binding(
                        &mut my_scope.export_generic_exts,
                        (*tkey, mname.clone()),
                        geid,
                        msg,
                    );
                }
            }
        }
    }

    if !matched {
        let priv_note = if target_scope.own_types.contains_key(name)
            || target_scope.own_generic_types.contains_key(name)
            || target_scope.own_funcs.contains_key(name)
            || target_scope.own_generic_funcs.contains_key(name)
            || target_scope.own_globals.contains_key(name)
            || target_scope.own_ext_methods.keys().any(|(_, m)| m == name)
            || target_scope.own_generic_exts.keys().any(|(_, m)| m == name)
        {
            format!("item '{name}' is private in target module (requires `pub`)")
        } else {
            format!("unknown item '{name}' in imported module")
        };
        return Err(CompileError::new(span, priv_note));
    }
    Ok(())
}

pub(super) fn is_reserved_type_name(name: &str) -> bool {
    Type::from_name(name).is_some()
        || matches!(
            name,
            "Error" | "Result" | "_" | "vec" | "list" | "string" | "ptr" | "self"
        )
}

pub(super) fn generic_param_name(p: &GenericParam) -> (&str, Span) {
    match p {
        GenericParam::Type { name, span, .. } | GenericParam::Const { name, span, .. } => {
            (name.as_str(), *span)
        }
    }
}

pub(super) fn validate_generic_params<'ast>(
    params: &[GenericParam],
    parent_params: &[GenericParam],
    cur_mod: ModuleId,
    all_scopes: &[ModScope],
    checker: &mut Checker<'ast>,
) -> Result<(), CompileError> {
    let mut seen: HashSet<&str> = parent_params
        .iter()
        .map(|p| generic_param_name(p).0)
        .collect();
    for p in params {
        let (name, span) = generic_param_name(p);
        if is_reserved_type_name(name) {
            return Err(CompileError::new(
                span,
                format!("generic parameter name '{name}' is reserved"),
            ));
        }
        if !seen.insert(name) {
            return Err(CompileError::new(
                span,
                format!("duplicate or shadowing generic parameter '{name}'"),
            ));
        }
        if let GenericParam::Const { ty: Some(tr), .. } = p {
            let cty = resolve_type(
                tr,
                cur_mod,
                all_scopes,
                checker,
                &SubstEnv::empty(),
                true,
                0,
            )?;
            if !cty.is_int() || cty == Type::Trit {
                return Err(CompileError::new(
                    tr.span,
                    format!(
                        "const generic parameter '{name}' requires balanced integer type (`i3`, `i9`, or `i27`), found `{}`",
                        checker.types.type_name(cty)
                    ),
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn sanitize_symbol(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub(super) fn format_mono_name(base: &str, args: &[MonoArg], types: &TypeRegistry) -> String {
    let parts: Vec<String> = args
        .iter()
        .map(|a| match a {
            MonoArg::Type(t) => types.type_name(*t),
            MonoArg::Const(n) => n.to_string(),
        })
        .collect();
    format!("{base}<{}>", parts.join(", "))
}

pub(super) fn resolve_module_path(
    scope: &ModScope,
    all_scopes: &[ModScope],
    segs: &[String],
    span: Span,
) -> Result<ModuleId, CompileError> {
    if segs.is_empty() {
        return Err(CompileError::new(span, "empty module path"));
    }
    if let Some(&mid) = scope.imported_full_mods.get(segs) {
        return Ok(mid);
    }
    let first = scope
        .visible_modules
        .get(&segs[0])
        .ok_or_else(|| CompileError::new(span, format!("unknown module '{}'", segs.join("."))))?
        .resolve(span)?;
    let mut cur = first;
    for seg in &segs[1..] {
        cur = all_scopes[cur.0]
            .export_modules
            .get(seg)
            .ok_or_else(|| {
                CompileError::new(span, format!("module has no exported submodule '{seg}'"))
            })?
            .resolve(span)?;
    }
    Ok(cur)
}

pub(super) fn resolve_type_path(
    path: &[String],
    cur_mod: ModuleId,
    all_scopes: &[ModScope],
    allow_builtin_scalar: bool,
    span: Span,
) -> Result<Type, CompileError> {
    if path.len() == 1 {
        let name = &path[0];
        if allow_builtin_scalar {
            if let Some(t) = Type::from_name(name) {
                return Ok(t);
            }
        }
        let scope = &all_scopes[cur_mod.0];
        if let Some(binding) = scope.visible_types.get(name) {
            return binding.resolve(span);
        }
        return Err(CompileError::new(span, format!("unknown type '{name}'")));
    }
    let scope = &all_scopes[cur_mod.0];
    let target_mid = resolve_module_path(scope, all_scopes, &path[..path.len() - 1], span)?;
    let tname = path.last().unwrap();
    all_scopes[target_mid.0]
        .export_types
        .get(tname)
        .ok_or_else(|| {
            if all_scopes[target_mid.0].own_types.contains_key(tname)
                || all_scopes[target_mid.0]
                    .own_generic_types
                    .contains_key(tname)
            {
                CompileError::new(span, format!("type '{tname}' is private (requires `pub`)"))
            } else {
                CompileError::new(
                    span,
                    format!(
                        "unknown type '{}' in module '{}'",
                        tname,
                        path[..path.len() - 1].join(".")
                    ),
                )
            }
        })?
        .resolve(span)
}

pub(super) fn resolve_generic_type_path(
    path: &[String],
    cur_mod: ModuleId,
    all_scopes: &[ModScope],
    span: Span,
) -> Result<GenericTypeTemplate, CompileError> {
    if path.len() == 1 {
        let name = &path[0];
        let scope = &all_scopes[cur_mod.0];
        if let Some(binding) = scope.visible_generic_types.get(name) {
            return binding.resolve(span);
        }
        return Err(CompileError::new(
            span,
            format!("unknown generic type '{name}'"),
        ));
    }
    let scope = &all_scopes[cur_mod.0];
    let target_mid = resolve_module_path(scope, all_scopes, &path[..path.len() - 1], span)?;
    let tname = path.last().unwrap();
    all_scopes[target_mid.0]
        .export_generic_types
        .get(tname)
        .ok_or_else(|| {
            if all_scopes[target_mid.0]
                .own_generic_types
                .contains_key(tname)
                || all_scopes[target_mid.0].own_types.contains_key(tname)
            {
                CompileError::new(span, format!("type '{tname}' is private (requires `pub`)"))
            } else {
                CompileError::new(
                    span,
                    format!(
                        "unknown type '{}' in module '{}'",
                        tname,
                        path[..path.len() - 1].join(".")
                    ),
                )
            }
        })?
        .resolve(span)
}

pub(super) fn classify_ext_target<'ast>(
    recv_tr: &TypeRef,
    mid: ModuleId,
    all_scopes: &[ModScope],
    checker: &mut Checker<'ast>,
    decl_generics: &[GenericParam],
) -> Result<ExtTargetKey, CompileError> {
    if recv_tr.single_name() == Some("ptr") {
        return Ok(ExtTargetKey::Ptr);
    }
    if recv_tr.is_var || recv_tr.nullable {
        return Err(CompileError::new(
            recv_tr.span,
            "invalid receiver type modifier on extension method",
        ));
    }
    match recv_tr.single_name() {
        Some("vec") => return Ok(ExtTargetKey::Vec),
        Some("list") => return Ok(ExtTargetKey::List),
        Some("Result") => return Ok(ExtTargetKey::Result),
        Some(name)
            if recv_tr.generics.is_empty()
                && decl_generics
                    .iter()
                    .any(|p| generic_param_name(p).0 == name) =>
        {
            return Err(CompileError::new(
                recv_tr.span,
                format!(
                    "extension method receiver cannot be bare generic parameter `{name}` (interfaces are deferred to P3-B2)"
                ),
            ));
        }
        _ => {}
    }
    if let Ok(tpl) = resolve_generic_type_path(&recv_tr.path, mid, all_scopes, recv_tr.span) {
        return Ok(match tpl {
            GenericTypeTemplate::Interface(_) => {
                return Err(CompileError::new(
                    recv_tr.span,
                    "expected a concrete extension receiver",
                ))
            }
            GenericTypeTemplate::Struct(gsid) => ExtTargetKey::GenericStruct(gsid),
            GenericTypeTemplate::Enum(geid) => ExtTargetKey::GenericEnum(geid),
        });
    }
    let concrete = resolve_type(
        recv_tr,
        mid,
        all_scopes,
        checker,
        &SubstEnv::empty(),
        true,
        0,
    )?;
    Ok(ExtTargetKey::Concrete(concrete))
}

pub(super) fn resolve_const_param_type<'ast>(
    param: &GenericParam,
    def_mod: ModuleId,
    all_scopes: &[ModScope],
    checker: &mut Checker<'ast>,
) -> Result<Type, CompileError> {
    let GenericParam::Const { name, ty, .. } = param else {
        unreachable!("expected const generic parameter");
    };
    match ty {
        Some(tr) => {
            let cty = resolve_type(
                tr,
                def_mod,
                all_scopes,
                checker,
                &SubstEnv::empty(),
                true,
                0,
            )?;
            if !cty.is_int() || cty == Type::Trit {
                return Err(CompileError::new(
                    tr.span,
                    format!(
                        "const generic parameter '{name}' requires balanced integer type (`i3`, `i9`, or `i27`), found `{}`",
                        checker.types.type_name(cty)
                    ),
                ));
            }
            Ok(cty)
        }
        None => Ok(Type::I27),
    }
}

pub(super) fn validate_const_param_value(
    name: &str,
    val: u32,
    declared_ty: Type,
    span: Span,
) -> Result<(), CompileError> {
    if i64::from(val) > btvm::core::H {
        return Err(CompileError::new(
            span,
            format!("const generic length {val} exceeds BTVM H bound"),
        ));
    }
    let (_, hi) = declared_ty
        .int_bounds()
        .expect("const generic parameter must have integer type");
    if i128::from(val) > hi {
        return Err(CompileError::new(
            span,
            format!(
                "const generic value {val} exceeds maximum ({hi}) for declared type `{}` of parameter `{name}`",
                declared_ty.name()
            ),
        ));
    }
    Ok(())
}

pub(super) fn resolve_const_arg(
    arg: &TypeArg,
    subst: &SubstEnv,
    param_span: Span,
) -> Result<u32, CompileError> {
    match arg {
        TypeArg::ConstInt(n, _) => Ok(*n),
        TypeArg::Type(tr)
            if tr.generics.is_empty() && !tr.is_var && !tr.nullable && tr.path.len() == 1 =>
        {
            subst
                .consts
                .get(&tr.path[0])
                .map(|&(n, _)| n)
                .ok_or_else(|| {
                    CompileError::new(
                        tr.span,
                        format!(
                            "const generic argument '{}' must be a non-negative integer constant or bound const parameter",
                            tr.path[0]
                        ),
                    )
                })
        }
        TypeArg::Type(tr) => Err(CompileError::new(
            tr.span.merge(param_span),
            "expected non-negative integer constant length for const generic argument",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_mono_args<'ast>(
    template_params: &[GenericParam],
    template_def_mod: ModuleId,
    type_args: &[TypeArg],
    cur_mod: ModuleId,
    all_scopes: &[ModScope],
    checker: &mut Checker<'ast>,
    subst: &SubstEnv,
    finalize_widths: bool,
    depth: usize,
    span: Span,
) -> Result<Vec<MonoArg>, CompileError> {
    if type_args.len() != template_params.len() {
        return Err(CompileError::new(
            span,
            format!(
                "expected {} generic argument(s), found {}",
                template_params.len(),
                type_args.len()
            ),
        ));
    }
    let mut out = Vec::with_capacity(template_params.len());
    for (param, arg) in template_params.iter().zip(type_args) {
        match param {
            GenericParam::Type { name, .. } => {
                let TypeArg::Type(inner) = arg else {
                    return Err(CompileError::new(
                        span,
                        format!("generic parameter `{name}` expects a type argument"),
                    ));
                };
                let resolved = resolve_type(
                    inner,
                    cur_mod,
                    all_scopes,
                    checker,
                    subst,
                    finalize_widths,
                    depth,
                )?;
                out.push(MonoArg::Type(resolved));
            }
            GenericParam::Const {
                name, span: pspan, ..
            } => {
                let val = resolve_const_arg(arg, subst, *pspan)?;
                let decl_ty =
                    resolve_const_param_type(param, template_def_mod, all_scopes, checker)?;
                validate_const_param_value(name, val, decl_ty, span)?;
                out.push(MonoArg::Const(val));
            }
        }
    }
    Ok(out)
}

pub(super) fn param_type(types: &mut TypeRegistry, param: &Param, ty: Type) -> Type {
    if param.is_variadic {
        Type::Slice(types.intern_slice(ty))
    } else {
        ty
    }
}

pub(super) fn resolve_type<'ast>(
    tr: &TypeRef,
    cur_mod: ModuleId,
    all_scopes: &[ModScope],
    checker: &mut Checker<'ast>,
    subst: &SubstEnv,
    finalize_widths: bool,
    depth: usize,
) -> Result<Type, CompileError> {
    if tr.single_name() == Some("ptr") {
        if tr.generics.len() != 1 {
            return Err(CompileError::new(
                tr.span,
                "`ptr<T>` expects exactly 1 type argument `T`",
            ));
        }
        let elem_ty = match &tr.generics[0] {
            TypeArg::Type(inner) => resolve_type(
                inner,
                cur_mod,
                all_scopes,
                checker,
                subst,
                finalize_widths,
                depth,
            )?,
            TypeArg::ConstInt(_, sp) => {
                return Err(CompileError::new(*sp, "`ptr<T>` argument must be a type"));
            }
        };
        let pid = checker.types.intern_ptr(elem_ty, tr.is_var, tr.nullable);
        return Ok(Type::Ptr(pid));
    }
    if tr.nullable {
        return Err(CompileError::new(
            tr.span,
            "suffix `?` is only supported on `ptr<T>` pointer types in P3-A4a",
        ));
    }
    if let Some(name) = tr.single_name() {
        if let Some(&ty) = subst.types.get(name) {
            if !tr.generics.is_empty() {
                return Err(CompileError::new(
                    tr.span,
                    format!("type parameter `{name}` cannot accept generic arguments"),
                ));
            }
            return view_qualified_type(ty, tr, checker);
        }
        if subst.consts.contains_key(name) {
            return Err(CompileError::new(
                tr.span,
                format!("const generic parameter `{name}` cannot be used as a type"),
            ));
        }
    }
    if tr.is_var && !is_iface_path(tr, cur_mod, all_scopes) {
        return Err(CompileError::new(
            tr.span,
            "`var` modifier requires a pointer or interface view",
        ));
    }
    if let Some(name @ ("Result" | "list")) = tr.single_name() {
        let arity = if name == "Result" { 2 } else { 1 };
        if tr.generics.len() != arity {
            return Err(CompileError::new(
                tr.span,
                format!("{name} expects {arity} type arguments"),
            ));
        }
        let mut args = Vec::new();
        for arg in &tr.generics {
            let TypeArg::Type(ty) = arg else {
                return Err(CompileError::new(tr.span, "expected type argument"));
            };
            args.push(resolve_type(
                ty,
                cur_mod,
                all_scopes,
                checker,
                subst,
                finalize_widths,
                depth,
            )?);
        }
        return Ok(if name == "Result" {
            if finalize_widths
                && checker.instantiating_types == 0
                && args
                    .iter()
                    .any(|&ty| checker.types.width_trits(ty) == u32::MAX)
            {
                return Err(CompileError::new(
                    tr.span,
                    "Result width exceeds u32 capacity",
                ));
            }
            Type::Enum(checker.types.intern_result(args[0], args[1]))
        } else if finalize_widths && checker.instantiating_types == 0 {
            Type::List(
                checker
                    .types
                    .intern_list_checked(args[0])
                    .map_err(|msg| CompileError::new(tr.span, msg))?,
            )
        } else {
            let lid = checker.types.intern_list(args[0]);
            checker.pending_layout_lists.push((lid, tr.span));
            Type::List(lid)
        });
    }
    if tr.single_name() == Some("vec") {
        if tr.generics.len() != 2 {
            return Err(CompileError::new(
                tr.span,
                "`vec<T, N>` expects exactly 2 arguments: element type `T` and constant length `N`",
            ));
        }
        let elem_ty = match &tr.generics[0] {
            TypeArg::Type(inner) => resolve_type(
                inner,
                cur_mod,
                all_scopes,
                checker,
                subst,
                finalize_widths,
                depth,
            )?,
            TypeArg::ConstInt(_, sp) => {
                return Err(CompileError::new(
                    *sp,
                    "first argument of `vec<T, N>` must be a type",
                ));
            }
        };
        let len = resolve_const_arg(&tr.generics[1], subst, tr.span)?;
        let vid = if finalize_widths && checker.instantiating_types == 0 {
            checker
                .types
                .intern_vec_checked(elem_ty, len)
                .map_err(|m| CompileError::new(tr.span, m))?
        } else {
            let vid = checker.types.intern_vec(elem_ty, len);
            checker.pending_layout_vecs.push((vid, tr.span));
            vid
        };
        return Ok(Type::Vec(vid));
    }

    if let Ok(concrete) = resolve_type_path(&tr.path, cur_mod, all_scopes, true, tr.span) {
        if !tr.generics.is_empty() {
            return Err(CompileError::new(
                tr.span,
                format!(
                    "type `{}` does not accept generic arguments",
                    tr.path.join(".")
                ),
            ));
        }
        return view_qualified_type(concrete, tr, checker);
    }

    let tpl = resolve_generic_type_path(&tr.path, cur_mod, all_scopes, tr.span)?;
    match tpl {
        GenericTypeTemplate::Interface(_) => {
            let id = resolve_iface(tr, cur_mod, all_scopes, checker, subst, depth)?;
            view_qualified_type(Type::IfaceView(id, false), tr, checker)
        }
        GenericTypeTemplate::Struct(gsid) => {
            let (def_mod, st_decl) = checker.generic_structs[gsid.0];
            let gen_params = &st_decl.generics;
            if tr.generics.is_empty() {
                return Err(CompileError::new(
                    tr.span,
                    format!(
                        "generic struct `{}` requires {} generic argument(s)",
                        tr.path.join("."),
                        gen_params.len()
                    ),
                ));
            }
            let args = resolve_mono_args(
                gen_params,
                def_mod,
                &tr.generics,
                cur_mod,
                all_scopes,
                checker,
                subst,
                finalize_widths,
                depth,
                tr.span,
            )?;
            let sid = checker.instantiate_struct(
                gsid,
                args,
                all_scopes,
                depth,
                finalize_widths,
                tr.span,
            )?;
            Ok(Type::Struct(sid))
        }
        GenericTypeTemplate::Enum(geid) => {
            let (def_mod, edecl) = checker.generic_enums[geid.0];
            let gen_params = &edecl.generics;
            if tr.generics.is_empty() {
                return Err(CompileError::new(
                    tr.span,
                    format!(
                        "generic enum `{}` requires {} generic argument(s)",
                        tr.path.join("."),
                        gen_params.len()
                    ),
                ));
            }
            let args = resolve_mono_args(
                gen_params,
                def_mod,
                &tr.generics,
                cur_mod,
                all_scopes,
                checker,
                subst,
                finalize_widths,
                depth,
                tr.span,
            )?;
            let eid = checker.instantiate_enum(
                geid,
                args,
                all_scopes,
                depth,
                finalize_widths,
                tr.span,
            )?;
            Ok(Type::Enum(eid))
        }
    }
}

pub(super) fn try_resolve_type_partial<'ast>(
    tr: &TypeRef,
    cur_mod: ModuleId,
    all_scopes: &[ModScope],
    checker: &mut Checker<'ast>,
    subst: &SubstEnv,
) -> Option<Type> {
    if tr.generics.is_empty() && tr.path.len() == 1 {
        if let Some(&ty) = subst.types.get(&tr.path[0]) {
            return (!tr.is_var && !tr.nullable).then_some(ty);
        }
    }
    resolve_type(tr, cur_mod, all_scopes, checker, subst, true, 0).ok()
}

pub(super) fn build_subst_from_mono<'ast>(
    params: &[GenericParam],
    args: &[MonoArg],
    def_mod: ModuleId,
    all_scopes: &[ModScope],
    checker: &mut Checker<'ast>,
) -> Result<SubstEnv, CompileError> {
    let mut env = SubstEnv::empty();
    for (p, a) in params.iter().zip(args) {
        match (p, a) {
            (GenericParam::Type { name, .. }, MonoArg::Type(t)) => {
                env.types.insert(name.clone(), *t);
            }
            (GenericParam::Const { name, .. }, MonoArg::Const(n)) => {
                let decl_ty = resolve_const_param_type(p, def_mod, all_scopes, checker)?;
                env.consts.insert(name.clone(), (*n, decl_ty));
            }
            _ => unreachable!("matched mono arg kinds"),
        }
    }
    checker.queue_bounds(params, def_mod, &env);
    Ok(env)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn unify_const_arg<'ast>(
    arg: &TypeArg,
    actual: u32,
    template_params: &[GenericParam],
    def_mod: ModuleId,
    all_scopes: &[ModScope],
    checker: &mut Checker<'ast>,
    subst: &mut SubstEnv,
    span: Span,
) -> Result<(), CompileError> {
    match arg {
        TypeArg::ConstInt(n, _) => {
            if *n != actual {
                return Err(CompileError::new(
                    span,
                    format!("const length mismatch: expected {n}, found {actual}"),
                ));
            }
            Ok(())
        }
        TypeArg::Type(tr)
            if tr.generics.is_empty() && !tr.is_var && !tr.nullable && tr.path.len() == 1 =>
        {
            let name = &tr.path[0];
            let Some(param) = template_params
                .iter()
                .find(|p| matches!(p, GenericParam::Const { name: cn, .. } if cn == name))
            else {
                return Err(CompileError::new(
                    tr.span,
                    format!("expected const generic parameter, found `{name}`"),
                ));
            };
            let decl_ty = resolve_const_param_type(param, def_mod, all_scopes, checker)?;
            validate_const_param_value(name, actual, decl_ty, span)?;
            if let Some(&(prev, _)) = subst.consts.get(name) {
                if prev != actual {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "conflicting lengths for const generic `{name}`: {prev} vs {actual}"
                        ),
                    ));
                }
            } else {
                subst.consts.insert(name.clone(), (actual, decl_ty));
            }
            Ok(())
        }
        _ => Err(CompileError::new(
            span,
            "invalid const generic position in pattern",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn unify_type_ref<'ast>(
    expected: &TypeRef,
    actual: Type,
    def_mod: ModuleId,
    all_scopes: &[ModScope],
    template_params: &[GenericParam],
    subst: &mut SubstEnv,
    expandable: &mut HashSet<String>,
    checker: &mut Checker<'ast>,
    allow_implicit_widen: bool,
    span: Span,
) -> Result<(), CompileError> {
    if let Some(name) = expected.single_name() {
        if template_params
            .iter()
            .any(|p| matches!(p, GenericParam::Type { name: pn, .. } if pn == name))
        {
            if matches!(actual, Type::Slice(_)) {
                return Err(CompileError::new(
                    span,
                    "a borrowed variadic slice cannot be used as a generic type argument",
                ));
            }
            if !expected.generics.is_empty() || expected.is_var || expected.nullable {
                return Err(CompileError::new(
                    expected.span,
                    format!("invalid modifiers on generic type parameter `{name}`"),
                ));
            }
            if let Some(&prev) = subst.types.get(name) {
                if prev == actual {
                    return Ok(());
                }
                if allow_implicit_widen {
                    if checker.types.can_implicit_widen(actual, prev) {
                        return Ok(());
                    }
                    if expandable.contains(name) {
                        if let Some(wider) = checker.types.unify_branch(prev, actual) {
                            subst.types.insert(name.to_string(), wider);
                            return Ok(());
                        }
                    }
                }
                return Err(CompileError::new(
                    span,
                    format!(
                        "conflicting types inferred for `{name}`: `{}` vs `{}`",
                        checker.types.type_name(prev),
                        checker.types.type_name(actual)
                    ),
                ));
            }
            subst.types.insert(name.to_string(), actual);
            if allow_implicit_widen {
                expandable.insert(name.to_string());
            } else {
                expandable.remove(name);
            }
            return Ok(());
        }
        if template_params
            .iter()
            .any(|p| matches!(p, GenericParam::Const { name: cn, .. } if cn == name))
        {
            return Err(CompileError::new(
                expected.span,
                format!("const generic parameter `{name}` cannot be matched as a type"),
            ));
        }
    }

    if expected.single_name() == Some("ptr") && expected.generics.len() == 1 {
        let Type::Ptr(pid) = actual else {
            return Err(CompileError::new(
                span,
                format!(
                    "expected pointer type, found `{}`",
                    checker.types.type_name(actual)
                ),
            ));
        };
        let pdef = checker.types.ptrs[pid.0].clone();
        let compat = if allow_implicit_widen {
            (pdef.is_var || !expected.is_var) && (!pdef.nullable || expected.nullable)
        } else {
            pdef.is_var == expected.is_var && pdef.nullable == expected.nullable
        };
        if !compat {
            return Err(CompileError::new(
                span,
                format!(
                    "incompatible pointer qualifiers for `{}`",
                    checker.types.type_name(actual)
                ),
            ));
        }
        let TypeArg::Type(inner) = &expected.generics[0] else {
            return Err(CompileError::new(
                expected.span,
                "expected type in `ptr<T>`",
            ));
        };
        return unify_type_ref(
            inner,
            pdef.elem,
            def_mod,
            all_scopes,
            template_params,
            subst,
            expandable,
            checker,
            false,
            span,
        );
    }

    if expected.single_name() == Some("vec") && expected.generics.len() == 2 {
        let Type::Vec(vid) = actual else {
            return Err(CompileError::new(
                span,
                format!(
                    "expected `vec`, found `{}`",
                    checker.types.type_name(actual)
                ),
            ));
        };
        let vdef = checker.types.vecs[vid.0].clone();
        let TypeArg::Type(inner) = &expected.generics[0] else {
            return Err(CompileError::new(
                expected.span,
                "expected element type in `vec`",
            ));
        };
        unify_type_ref(
            inner,
            vdef.elem,
            def_mod,
            all_scopes,
            template_params,
            subst,
            expandable,
            checker,
            false,
            span,
        )?;
        return unify_const_arg(
            &expected.generics[1],
            vdef.len,
            template_params,
            def_mod,
            all_scopes,
            checker,
            subst,
            span,
        );
    }

    if expected.single_name() == Some("list") && expected.generics.len() == 1 {
        let Type::List(lid) = actual else {
            return Err(CompileError::new(
                span,
                format!(
                    "expected `list`, found `{}`",
                    checker.types.type_name(actual)
                ),
            ));
        };
        let elem = checker.types.lists[lid.0].elem;
        let TypeArg::Type(inner) = &expected.generics[0] else {
            return Err(CompileError::new(
                expected.span,
                "expected element type in `list`",
            ));
        };
        return unify_type_ref(
            inner,
            elem,
            def_mod,
            all_scopes,
            template_params,
            subst,
            expandable,
            checker,
            false,
            span,
        );
    }

    if expected.single_name() == Some("Result") && expected.generics.len() == 2 {
        let Type::Enum(eid) = actual else {
            return Err(CompileError::new(
                span,
                format!(
                    "expected `Result`, found `{}`",
                    checker.types.type_name(actual)
                ),
            ));
        };
        let Some((ok_ty, err_ty)) = checker.types.result_types(eid) else {
            return Err(CompileError::new(
                span,
                format!(
                    "expected `Result`, found `{}`",
                    checker.types.type_name(actual)
                ),
            ));
        };
        for (arg, ty) in expected.generics.iter().zip([ok_ty, err_ty]) {
            let TypeArg::Type(inner) = arg else {
                return Err(CompileError::new(
                    expected.span,
                    "expected type in `Result`",
                ));
            };
            unify_type_ref(
                inner,
                ty,
                def_mod,
                all_scopes,
                template_params,
                subst,
                expandable,
                checker,
                false,
                span,
            )?;
        }
        return Ok(());
    }

    if !expected.generics.is_empty() {
        if let Ok(tpl) =
            resolve_generic_type_path(&expected.path, def_mod, all_scopes, expected.span)
        {
            let (template, origin) = match (tpl, actual) {
                (GenericTypeTemplate::Struct(t), Type::Struct(id)) => {
                    (t.0, checker.types.struct_origin(id))
                }
                (GenericTypeTemplate::Enum(t), Type::Enum(id)) => {
                    (t.0, checker.types.enum_origin(id))
                }
                (GenericTypeTemplate::Interface(t), Type::IfaceView(id, is_var)) => {
                    if expected.is_var != is_var && !(allow_implicit_widen && is_var) {
                        return Err(CompileError::new(
                            span,
                            "interface view mutability mismatch",
                        ));
                    }
                    (t.0, checker.types.iface_origin(id))
                }
                _ => {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "type mismatch: expected `{}`, found `{}`",
                            expected.path.join("."),
                            checker.types.type_name(actual)
                        ),
                    ))
                }
            };
            let Some((orig_id, orig_args)) = origin else {
                return Err(CompileError::new(span, "expected a generic type instance"));
            };
            if orig_id != template || expected.generics.len() != orig_args.len() {
                return Err(CompileError::new(
                    span,
                    format!(
                        "type mismatch: expected `{}`, found `{}`",
                        expected.path.join("."),
                        checker.types.type_name(actual)
                    ),
                ));
            }
            let orig_args = orig_args.to_vec();
            for (targ, marg) in expected.generics.iter().zip(orig_args) {
                match (targ, marg) {
                    (TypeArg::Type(inner), MonoArg::Type(mty)) => {
                        unify_type_ref(
                            inner,
                            mty,
                            def_mod,
                            all_scopes,
                            template_params,
                            subst,
                            expandable,
                            checker,
                            false,
                            span,
                        )?;
                    }
                    (arg, MonoArg::Const(mc)) => {
                        unify_const_arg(
                            arg,
                            mc,
                            template_params,
                            def_mod,
                            all_scopes,
                            checker,
                            subst,
                            span,
                        )?;
                    }
                    _ => {
                        return Err(CompileError::new(span, "mismatched generic argument kind"));
                    }
                }
            }
            return Ok(());
        }
    }

    let concrete = resolve_type(expected, def_mod, all_scopes, checker, subst, true, 0)?;
    let ok = if allow_implicit_widen {
        checker.types.can_implicit_widen(actual, concrete)
    } else {
        actual == concrete
    };
    if !ok {
        return Err(CompileError::new(
            span,
            format!(
                "expected `{}`, found `{}`",
                checker.types.type_name(concrete),
                checker.types.type_name(actual)
            ),
        ));
    }
    Ok(())
}
