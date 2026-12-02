use super::*;

pub(in crate::check) fn build_subst_from_mono<'ast>(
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
pub(in crate::check) fn unify_const_arg<'ast>(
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
pub(in crate::check) fn unify_type_ref<'ast>(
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
                    if expandable.contains(name)
                        && let Some(wider) = checker.types.unify_branch(prev, actual)
                    {
                        subst.types.insert(name.to_string(), wider);
                        return Ok(());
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

    if !expected.generics.is_empty()
        && let Ok(tpl) =
            resolve_generic_type_path(&expected.path, def_mod, all_scopes, expected.span)
    {
        let (template, origin) = match (tpl, actual) {
            (GenericTypeTemplate::Struct(t), Type::Struct(id)) => {
                (t.0, checker.types.struct_origin(id))
            }
            (GenericTypeTemplate::Enum(t), Type::Enum(id)) => (t.0, checker.types.enum_origin(id)),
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
                ));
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
