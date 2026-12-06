use super::*;

#[allow(clippy::too_many_arguments)]
pub(in crate::check) fn resolve_mono_args<'ast>(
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

pub(in crate::check) fn validate_type_alias_cycles(
    scopes: &[ModScope],
    checker: &Checker<'_>,
) -> Result<(), CompileError> {
    fn walk_tr(
        tr: &TypeRef,
        mid: ModuleId,
        scopes: &[ModScope],
        checker: &Checker<'_>,
        state: &mut [u8],
    ) -> Result<(), CompileError> {
        if let Some(elems) = &tr.tuple_elems {
            for el in elems {
                walk_tr(el, mid, scopes, checker, state)?;
            }
            return Ok(());
        }
        if let Some(sig) = &tr.func_sig {
            for (_, pty) in &sig.params {
                walk_tr(pty, mid, scopes, checker, state)?;
            }
            return walk_tr(&sig.ret, mid, scopes, checker, state);
        }
        if let Ok(GenericTypeTemplate::TypeAlias(next)) =
            resolve_generic_type_path(&tr.path, mid, scopes, tr.span)
        {
            if state[next.0] == 1 {
                return Err(checker.attach_mod_err(
                    mid,
                    CompileError::new(
                        tr.span,
                        format!(
                            "cyclic type alias definition involving '{}'",
                            checker.type_aliases[next.0].1.name
                        ),
                    ),
                ));
            }
            dfs(next.0, scopes, checker, state)?;
        }
        for arg in &tr.generics {
            if let TypeArg::Type(inner) = arg {
                walk_tr(inner, mid, scopes, checker, state)?;
            }
        }
        Ok(())
    }

    fn dfs(
        id: usize,
        scopes: &[ModScope],
        checker: &Checker<'_>,
        state: &mut [u8],
    ) -> Result<(), CompileError> {
        if state[id] == 2 || state[id] == 1 {
            return Ok(());
        }
        state[id] = 1;
        let (mid, decl) = checker.type_aliases[id];
        walk_tr(&decl.target, mid, scopes, checker, state)?;
        state[id] = 2;
        Ok(())
    }

    let mut state = vec![0u8; checker.type_aliases.len()];
    for i in 0..checker.type_aliases.len() {
        dfs(i, scopes, checker, &mut state)?;
    }
    Ok(())
}

pub(in crate::check) fn param_type(types: &mut TypeRegistry, param: &Param, ty: Type) -> Type {
    if param.is_variadic {
        Type::Slice(types.intern_slice(ty))
    } else {
        ty
    }
}

pub(in crate::check) fn resolve_type<'ast>(
    tr: &TypeRef,
    cur_mod: ModuleId,
    all_scopes: &[ModScope],
    checker: &mut Checker<'ast>,
    subst: &SubstEnv,
    finalize_widths: bool,
    depth: usize,
) -> Result<Type, CompileError> {
    if let Some(elems) = &tr.tuple_elems {
        if tr.is_var || tr.nullable {
            return Err(CompileError::new(
                tr.span,
                "tuple types cannot have `var` or `?` modifiers",
            ));
        }
        let mut resolved = Vec::with_capacity(elems.len());
        for el in elems {
            let ety = resolve_type(
                el,
                cur_mod,
                all_scopes,
                checker,
                subst,
                finalize_widths,
                depth,
            )?;
            if ety == Type::Unit {
                return Err(CompileError::new(
                    el.span,
                    "tuple element cannot have `unit` type",
                ));
            }
            resolved.push(ety);
        }
        return Ok(checker.types.intern_tuple(resolved));
    }
    if let Some(sig) = &tr.func_sig {
        if tr.nullable {
            return Err(CompileError::new(
                tr.span,
                "function types do not support `?` nullable suffix",
            ));
        }
        let mut params = Vec::with_capacity(sig.params.len());
        for (mode, pty_ref) in &sig.params {
            let pty = resolve_type(
                pty_ref,
                cur_mod,
                all_scopes,
                checker,
                subst,
                finalize_widths,
                depth,
            )?;
            params.push((*mode, pty));
        }
        let ret = resolve_type(
            &sig.ret,
            cur_mod,
            all_scopes,
            checker,
            subst,
            finalize_widths,
            depth,
        )?;
        let fid = checker.types.intern_func_type(params, ret);
        return Ok(Type::Func(fid, tr.is_var));
    }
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
    if tr.is_var
        && !is_iface_path(tr, cur_mod, all_scopes)
        && !matches!(
            resolve_generic_type_path(&tr.path, cur_mod, all_scopes, tr.span),
            Ok(GenericTypeTemplate::TypeAlias(_))
        )
    {
        return Err(CompileError::new(
            tr.span,
            "`var` modifier requires a pointer, interface view, or function view",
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
        GenericTypeTemplate::TypeAlias(taid) => {
            if depth >= MAX_MONO_DEPTH {
                return Err(CompileError::new(
                    tr.span,
                    "cyclic or overly deep type alias expansion",
                ));
            }
            let (def_mod, decl) = checker.type_aliases[taid.0];
            let target_ty = if decl.generics.is_empty() {
                if !tr.generics.is_empty() {
                    return Err(CompileError::new(
                        tr.span,
                        format!(
                            "type alias `{}` does not accept generic arguments",
                            decl.name
                        ),
                    ));
                }
                resolve_type(
                    &decl.target,
                    def_mod,
                    all_scopes,
                    checker,
                    &SubstEnv::empty(),
                    finalize_widths,
                    depth + 1,
                )?
            } else {
                let args = resolve_mono_args(
                    &decl.generics,
                    def_mod,
                    &tr.generics,
                    cur_mod,
                    all_scopes,
                    checker,
                    subst,
                    finalize_widths,
                    depth + 1,
                    tr.span,
                )?;
                let child_subst =
                    build_subst_from_mono(&decl.generics, &args, def_mod, all_scopes, checker)?;
                resolve_type(
                    &decl.target,
                    def_mod,
                    all_scopes,
                    checker,
                    &child_subst,
                    finalize_widths,
                    depth + 1,
                )?
            };
            view_qualified_type(target_ty, tr, checker)
        }
    }
}

pub(in crate::check) fn try_resolve_type_partial<'ast>(
    tr: &TypeRef,
    cur_mod: ModuleId,
    all_scopes: &[ModScope],
    checker: &mut Checker<'ast>,
    subst: &SubstEnv,
) -> Option<Type> {
    if tr.generics.is_empty()
        && tr.path.len() == 1
        && let Some(&ty) = subst.types.get(&tr.path[0])
    {
        return (!tr.is_var && !tr.nullable).then_some(ty);
    }
    resolve_type(tr, cur_mod, all_scopes, checker, subst, true, 0).ok()
}
