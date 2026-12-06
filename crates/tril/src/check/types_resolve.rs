//! Submodule extracted from check.rs.

use super::*;

mod resolve;
mod unify;

pub(super) use resolve::*;
pub(super) use unify::*;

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
            "Error"
                | "Range"
                | "RangeInclusive"
                | "Result"
                | "_"
                | "vec"
                | "list"
                | "string"
                | "ptr"
                | "self"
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
        if allow_builtin_scalar && let Some(t) = Type::from_name(name) {
            return Ok(t);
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
        match tpl {
            GenericTypeTemplate::Interface(_) => {
                return Err(CompileError::new(
                    recv_tr.span,
                    "expected a concrete extension receiver",
                ));
            }
            GenericTypeTemplate::Struct(gsid) => return Ok(ExtTargetKey::GenericStruct(gsid)),
            GenericTypeTemplate::Enum(geid) => return Ok(ExtTargetKey::GenericEnum(geid)),
            GenericTypeTemplate::TypeAlias(_) => {}
        }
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
