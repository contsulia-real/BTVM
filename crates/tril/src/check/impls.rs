use super::*;
use crate::types::IfaceId;

#[derive(Clone)]
pub(super) struct MethodTemplate<'ast> {
    pub(super) owner: ModuleId,
    pub(super) target: Type,
    pub(super) iface: IfaceId,
    pub(super) index: usize,
    pub(super) decl: PendingBodyKind<'ast>,
    pub(super) env: SubstEnv,
}

#[derive(Default)]
pub(super) struct ImplTable<'ast> {
    // Attached implementations have the same visibility as the implementing type.
    pub(super) attached: HashMap<Type, (ModuleId, &'ast [TypeRef])>,
    pub(super) extensions: Vec<(ModuleId, &'ast ExtendDecl)>,
    pub(super) resolved: HashMap<(Type, IfaceId), (ModuleId, bool, Vec<FuncSig>)>,
    pub(super) builtin_display: HashSet<Type>,
    pub(super) builtin_ops: HashSet<(Type, IfaceId)>,
    pub(super) generic_methods: HashMap<(Type, IfaceId, usize), MethodTemplate<'ast>>,
    pub(super) resolving: HashSet<Type>,
    pub(super) checked: HashSet<Type>,
    pub(super) applied_extensions: HashSet<(Type, usize)>,
    pub(super) pending_types: Vec<(Type, Span)>,
    pub(super) bounds: Vec<(Type, TypeRef, ModuleId, SubstEnv)>,
    pub(super) super_bounds: Vec<(Type, IfaceId, ModuleId, Span)>,
}

mod builtin_clone;
mod builtin_hash;
mod builtins;
mod dispatch;

impl<'ast> Checker<'ast> {
    // Materialize primitive methods on demand so programs only emit the formatters they use.
    pub(super) fn ensure_display_method(&mut self, ty: Type) {
        if !(ty.is_numeric() || matches!(ty, Type::String | Type::Bool))
            || self.impls.resolved.contains_key(&(ty, DISPLAY))
        {
            return;
        }
        let mid = self.iface_decls[DISPLAY.0].0;
        let id = FuncId(self.funcs.len());
        let symbol = format!("__display_{}_fmt", self.types.type_name(ty));
        let span = Span::default();
        let receiver = VarId(0);
        let sig = FuncSig {
            id,
            owner_mod: mid.0,
            is_pub: true,
            symbol: symbol.clone(),
            is_variadic: false,
            params: vec![(ParamMode::Val, "self".into(), ty)],
            return_type: Type::String,
        };
        let value = TypedExpr {
            kind: TypedExprKind::StringOp {
                op: if ty == Type::String {
                    StringOp::Clone
                } else {
                    StringOp::Format
                },
                args: vec![TypedExpr {
                    kind: TypedExprKind::Var {
                        id: receiver,
                        is_global: false,
                    },
                    ty,
                    span,
                }],
            },
            ty: Type::String,
            span,
        };
        self.funcs.push(Some(TypedFunc {
            id,
            symbol,
            params: vec![receiver],
            return_type: Type::String,
            locals: vec![TypedVar {
                id: receiver,
                name: "self".into(),
                ty,
                is_param: true,
                is_var: false,
                is_move_param: false,
                is_borrowed_ptr: false,
            }],
            body: TypedBlock {
                owned_locals: vec![],
                stmts: vec![TypedStmt::Return { value: Some(value) }],
            },
            extern_link: None,
            mod_id: None,
            span,
            source_file: None,
            closure_captures: Vec::new(),
        }));
        self.method_targets.insert(id, ty);
        self.impls.builtin_display.insert(ty);
        self.impls
            .resolved
            .insert((ty, DISPLAY), (mid, true, vec![sig]));
    }

    pub(super) fn register_impl_declarations(
        &mut self,
        mid: ModuleId,
        items: &'ast [TopItem],
        structs: &[(StructId, ModuleId, &'ast StructDecl)],
        enums: &[(EnumId, ModuleId, &'ast EnumDecl)],
        scopes: &[ModScope],
    ) -> Result<(), CompileError> {
        for &(id, owner, decl) in structs {
            if owner == mid && !decl.implements.is_empty() {
                self.impls
                    .attached
                    .insert(Type::Struct(id), (mid, &decl.implements));
                self.impls.pending_types.push((Type::Struct(id), decl.span));
            }
        }
        for &(id, owner, decl) in enums {
            if owner == mid && !decl.implements.is_empty() {
                self.impls
                    .attached
                    .insert(Type::Enum(id), (mid, &decl.implements));
                self.impls.pending_types.push((Type::Enum(id), decl.span));
            }
        }
        for item in items {
            if let TopItem::Extend(decl) = item {
                validate_generic_params(&decl.generics, &[], mid, scopes, self)?;
                if decl.generics.is_empty() {
                    let ty =
                        resolve_type(&decl.target, mid, scopes, self, &SubstEnv::empty(), true, 0)?;
                    self.impls.pending_types.push((ty, decl.span));
                }
                self.impls.extensions.push((mid, decl));
            }
        }
        Ok(())
    }

    pub(super) fn queue_bounds(&mut self, params: &[GenericParam], mid: ModuleId, env: &SubstEnv) {
        for param in params {
            if let GenericParam::Type { name, bounds, .. } = param {
                for bound in bounds {
                    self.impls
                        .bounds
                        .push((env.types[name], bound.clone(), mid, env.clone()));
                }
            }
        }
    }

    pub(super) fn check_pending_impls(&mut self, scopes: &[ModScope]) -> Result<(), CompileError> {
        loop {
            while let Some((ty, span)) = self.impls.pending_types.pop() {
                self.ensure_impls(ty, scopes, 0, span)?;
            }
            if let Some((ty, sup_id, mid, span)) = self.impls.super_bounds.pop() {
                self.require_iface_impl(ty, sup_id, mid, scopes, 0, span)?;
                continue;
            }
            let Some((ty, bound, mid, env)) = self.impls.bounds.pop() else {
                break;
            };
            let id = resolve_iface(&bound, mid, scopes, self, &env, 0)?;
            self.require_iface_impl(ty, id, mid, scopes, 0, bound.span)?;
        }
        Ok(())
    }

    pub(super) fn require_iface_impl(
        &mut self,
        ty: Type,
        iface: IfaceId,
        mid: ModuleId,
        scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<Vec<FuncSig>, CompileError> {
        self.ensure_impls(ty, scopes, depth, span)?;
        if matches!(
            iface,
            DISPLAY | EQ | ORD | HASH | CLONE | ADD | SUB | MUL | DIV | MOD | NEG
        ) {
            self.ensure_builtin_iface_impl(ty, iface, mid, scopes, depth, span)?;
        }
        if let Some((owner, public, methods)) = self.impls.resolved.get(&(ty, iface))
            && (*public || *owner == mid)
        {
            return Ok(methods.clone());
        }
        Err(CompileError::new(
            span,
            format!(
                "type '{}' does not implement interface '{}' in this module",
                self.types.type_name(ty),
                self.types.ifaces[iface.0].name
            ),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn find_impl_method(
        &mut self,
        ty: Type,
        name: &str,
        is_static: bool,
        arg_count: usize,
        mid: ModuleId,
        scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<Option<FuncSig>, CompileError> {
        let iface_visible = |iface: IfaceId, iname: &str| {
            matches!(scopes[mid.0].visible_types.get(iname),
                Some(Binding::Unique(Type::IfaceView(id, false))) if *id == iface)
        };
        let display_visible = iface_visible(DISPLAY, "Display");
        self.ensure_impls(ty, scopes, depth, span)?;
        let mut found: Option<&FuncSig> = None;
        for ((target, iface), (owner, public, methods)) in &self.impls.resolved {
            if *target != ty
                || (!*public && *owner != mid)
                || (*iface == DISPLAY
                    && (!display_visible || self.impls.builtin_display.contains(&ty)))
                || self.impls.builtin_ops.contains(&(*target, *iface))
            {
                continue;
            }
            if let Some(idx) = self.iface_decls[iface.0]
                .1
                .methods
                .iter()
                .filter(|m| m.generics.is_empty())
                .position(|m| m.name == name && m.self_param.is_none() == is_static)
            {
                if found.is_some_and(|sig| sig.id != methods[idx].id) {
                    return Err(CompileError::new(
                        span,
                        format!("ambiguous interface method '{name}'"),
                    ));
                }
                found = Some(&methods[idx]);
            }
        }
        if let Some(method) = found
            && !(display_visible
                && name == "fmt"
                && !is_static
                && arg_count == 1
                && (method.is_variadic || method.params.len() != 1))
        {
            return Ok(Some(method.clone()));
        }
        if display_visible && name == "fmt" && !is_static {
            self.ensure_display_method(ty);
            if self.impls.builtin_display.contains(&ty) {
                return Ok(Some(self.impls.resolved[&(ty, DISPLAY)].2[0].clone()));
            }
        }
        let has_custom = self.methods.contains_key(&(ty, name.to_string()))
            || scopes[mid.0]
                .visible_ext_methods
                .contains_key(&(ty, name.to_string()));
        if !is_static && !has_custom {
            let cand = match name {
                "eq" if arg_count == 2 && iface_visible(EQ, "Eq") => Some((EQ, 0)),
                "ne" if arg_count == 2 && iface_visible(EQ, "Eq") => Some((EQ, 1)),
                "cmp" if arg_count == 2 && iface_visible(ORD, "Ord") => Some((ORD, 0)),
                "lt" if arg_count == 2 && iface_visible(ORD, "Ord") => Some((ORD, 1)),
                "le" if arg_count == 2 && iface_visible(ORD, "Ord") => Some((ORD, 2)),
                "gt" if arg_count == 2 && iface_visible(ORD, "Ord") => Some((ORD, 3)),
                "ge" if arg_count == 2 && iface_visible(ORD, "Ord") => Some((ORD, 4)),
                "hash" if arg_count == 1 && iface_visible(HASH, "Hash") => Some((HASH, 0)),
                "clone" if arg_count == 1 && iface_visible(CLONE, "Clone") => Some((CLONE, 0)),
                "add" if arg_count == 2 && iface_visible(ADD, "Add") => Some((ADD, 0)),
                "sub" if arg_count == 2 && iface_visible(SUB, "Sub") => Some((SUB, 0)),
                "mul" if arg_count == 2 && iface_visible(MUL, "Mul") => Some((MUL, 0)),
                "div" if arg_count == 2 && iface_visible(DIV, "Div") => Some((DIV, 0)),
                "rem" if arg_count == 2 && iface_visible(MOD, "Mod") => Some((MOD, 0)),
                "neg" if arg_count == 1 && iface_visible(NEG, "Neg") => Some((NEG, 0)),
                _ => None,
            };
            if let Some((bi, idx)) = cand {
                self.ensure_builtin_iface_impl(ty, bi, mid, scopes, depth, span)?;
                if self.impls.builtin_ops.contains(&(ty, bi))
                    && let Some((owner, public, methods)) = self.impls.resolved.get(&(ty, bi))
                    && (*public || *owner == mid)
                {
                    return Ok(Some(methods[idx].clone()));
                }
            }
        }
        Ok(None)
    }

    pub(super) fn ensure_impls(
        &mut self,
        ty: Type,
        scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<(), CompileError> {
        if self.impls.checked.contains(&ty) || !self.impls.resolving.insert(ty) {
            return Ok(());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "interface implementation depth limit exceeded",
            ));
        }
        let mut attached = self
            .impls
            .attached
            .get(&ty)
            .map(|&(mid, refs)| (mid, refs, SubstEnv::empty()));
        match ty {
            Type::Struct(id) => {
                if let Some((template, args)) = self.types.struct_origin(id) {
                    let (mid, decl) = self.generic_structs[template];
                    if !decl.implements.is_empty() {
                        let args = args.to_vec();
                        let env = build_subst_from_mono(&decl.generics, &args, mid, scopes, self)?;
                        attached = Some((mid, &decl.implements, env));
                    }
                }
            }
            Type::Enum(id) => {
                if let Some((template, args)) = self.types.enum_origin(id) {
                    let (mid, decl) = self.generic_enums[template];
                    if !decl.implements.is_empty() {
                        let args = args.to_vec();
                        let env = build_subst_from_mono(&decl.generics, &args, mid, scopes, self)?;
                        attached = Some((mid, &decl.implements, env));
                    }
                }
            }
            _ => {}
        }
        if let Some((mid, refs, mut env)) = attached {
            env.types.insert("Self".into(), ty);
            for tr in refs {
                let iface = resolve_iface(tr, mid, scopes, self, &env, depth + 1)?;
                self.register_impl(ty, iface, mid, None, true, &env, scopes, depth, tr.span)?;
            }
        }
        loop {
            let mut changed = false;
            for i in 0..self.impls.extensions.len() {
                if !self.impls.applied_extensions.contains(&(ty, i))
                    && self.try_apply_extension(ty, i, scopes, depth)?
                {
                    self.impls.applied_extensions.insert((ty, i));
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        self.impls.resolving.remove(&ty);
        self.impls.checked.insert(ty);
        Ok(())
    }

    pub(super) fn try_apply_extension(
        &mut self,
        ty: Type,
        index: usize,
        scopes: &[ModScope],
        depth: usize,
    ) -> Result<bool, CompileError> {
        let (mid, decl) = self.impls.extensions[index];
        let mut env = SubstEnv::empty();
        if unify_type_ref(
            &decl.target,
            ty,
            mid,
            scopes,
            &decl.generics,
            &mut env,
            &mut HashSet::new(),
            self,
            false,
            decl.span,
        )
        .is_err()
        {
            return Ok(false);
        }
        for param in &decl.generics {
            let (name, span) = generic_param_name(param);
            if !env.types.contains_key(name) && !env.consts.contains_key(name) {
                return Err(CompileError::new(
                    span,
                    format!("unconstrained extend parameter '{name}'"),
                ));
            }
        }
        for param in &decl.generics {
            if let GenericParam::Type { name, bounds, .. } = param {
                for bound in bounds {
                    let needed = resolve_iface(bound, mid, scopes, self, &env, depth + 1)?;
                    let inner = env.types[name];
                    self.ensure_impls(inner, scopes, depth + 1, bound.span)?;
                    if matches!(
                        needed,
                        DISPLAY | EQ | ORD | HASH | CLONE | ADD | SUB | MUL | DIV | MOD | NEG
                    ) {
                        self.ensure_builtin_iface_impl(
                            inner,
                            needed,
                            mid,
                            scopes,
                            depth + 1,
                            bound.span,
                        )?;
                    }
                    if !self
                        .impls
                        .resolved
                        .get(&(inner, needed))
                        .is_some_and(|(owner, public, _)| *public || *owner == mid)
                    {
                        return Ok(false);
                    }
                }
            }
        }
        env.types.insert("Self".into(), ty);
        let iface = resolve_iface(&decl.iface, mid, scopes, self, &env, depth + 1)?;
        self.register_impl(
            ty,
            iface,
            mid,
            Some(&decl.methods),
            decl.is_pub,
            &env,
            scopes,
            depth,
            decl.span,
        )?;
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn register_impl(
        &mut self,
        ty: Type,
        iface: IfaceId,
        mid: ModuleId,
        body: Option<&'ast [FuncDecl]>,
        public: bool,
        env: &SubstEnv,
        scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<(), CompileError> {
        let iface_name = self.types.ifaces[iface.0].name.clone();
        if iface == DISPLAY {
            self.ensure_display_method(ty);
        } else if matches!(iface, EQ | ORD | HASH | CLONE)
            && (ty.is_numeric() || matches!(ty, Type::Bool | Type::String))
        {
            self.ensure_builtin_iface_impl(ty, iface, mid, scopes, depth, span)?;
        }
        if self.impls.resolved.contains_key(&(ty, iface)) {
            return Err(CompileError::new(
                span,
                format!(
                    "duplicate implementation of interface '{iface_name}' for '{}'",
                    self.types.type_name(ty)
                ),
            ));
        }
        let (iface_mod, iface_decl, mut iface_env) = self.iface_decls[iface.0].clone();
        iface_env.types.insert("Self".into(), ty);
        let expected = &iface_decl.methods;
        if let Some(methods) = body {
            let mut seen = HashSet::new();
            for m in methods {
                if !expected.iter().any(|r| r.name == m.name) {
                    return Err(CompileError::new(
                        m.span,
                        format!(
                            "extra method '{}' is not declared by interface '{iface_name}'",
                            m.name
                        ),
                    ));
                }
                if !seen.insert(&m.name) {
                    return Err(CompileError::new(
                        m.span,
                        format!("duplicate implementation of method '{}'", m.name),
                    ));
                }
            }
        }
        let mut signatures = Vec::new();
        for (index, requirement) in expected.iter().enumerate() {
            if !requirement.generics.is_empty() {
                let explicit = body
                    .and_then(|ms| ms.iter().find(|m| m.name == requirement.name))
                    .or_else(|| match ty {
                        Type::Struct(id) if body.is_none() => {
                            let source =
                                self.concrete_struct_decls
                                    .get(&id)
                                    .map(|p| p.1)
                                    .or_else(|| {
                                        self.types
                                            .struct_origin(id)
                                            .map(|(n, _)| self.generic_structs[n].1)
                                    });
                            source
                                .and_then(|d| d.methods.iter().find(|m| m.name == requirement.name))
                        }
                        _ => None,
                    });
                if let Some(decl) = explicit {
                    validate_generic_params(&decl.generics, &[], mid, scopes, self)?;
                    let actual_shape = self.method_shape(
                        decl.self_param,
                        &decl.generics,
                        &decl.params,
                        &decl.return_type,
                        mid,
                        scopes,
                        env,
                    )?;
                    let expected_shape = self.method_shape(
                        requirement.self_param,
                        &requirement.generics,
                        &requirement.params,
                        &requirement.return_type,
                        iface_mod,
                        scopes,
                        &iface_env,
                    )?;
                    if actual_shape != expected_shape {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "signature mismatch for interface method '{iface_name}.{}'",
                                requirement.name
                            ),
                        ));
                    }
                    self.impls.generic_methods.insert(
                        (ty, iface, index),
                        MethodTemplate {
                            owner: mid,
                            target: ty,
                            iface,
                            index,
                            decl: PendingBodyKind::Func(decl),
                            env: env.clone(),
                        },
                    );
                } else if requirement.body.is_some() {
                    self.impls.generic_methods.insert(
                        (ty, iface, index),
                        MethodTemplate {
                            owner: iface_mod,
                            target: ty,
                            iface,
                            index,
                            decl: PendingBodyKind::IfaceDefault(requirement),
                            env: iface_env.clone(),
                        },
                    );
                } else {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "missing generic method '{}' required by interface '{iface_name}'",
                            requirement.name
                        ),
                    ));
                }
                continue;
            }
            let required = self.iface_method_signature(iface, ty, index, scopes, depth + 1)?;
            let synthesize_default = |this: &mut Self| -> Result<FuncSig, CompileError> {
                let recv = sanitize_symbol(&this.types.type_name(ty));
                let sig = this.register_method_sig_parts(
                    iface_mod,
                    scopes,
                    ty,
                    &recv,
                    &required.name,
                    true,
                    requirement.self_param,
                    &requirement.params,
                    &requirement.return_type,
                    "__impl",
                    &iface_env,
                    depth + 1,
                )?;
                this.mono_worklist.push_back(PendingMonoBody {
                    mod_id: iface_mod,
                    id: sig.id,
                    sig: sig.clone(),
                    kind: PendingBodyKind::IfaceDefault(requirement),
                    subst: iface_env.clone(),
                    mono_depth: depth + 1,
                });
                Ok(sig)
            };

            let sig = if let Some(methods) = body {
                if let Some(m) = methods.iter().find(|m| m.name == required.name) {
                    if !m.generics.is_empty() {
                        return Err(CompileError::new(
                            m.span,
                            format!(
                                "unexpected generic parameters on interface method '{}'",
                                m.name
                            ),
                        ));
                    }
                    let recv = sanitize_symbol(&self.types.type_name(ty));
                    let sig = self.register_method_sig(
                        mid,
                        scopes,
                        ty,
                        &recv,
                        m,
                        "__impl",
                        env,
                        depth + 1,
                    )?;
                    self.mono_worklist.push_back(PendingMonoBody {
                        mod_id: mid,
                        id: sig.id,
                        sig: sig.clone(),
                        kind: PendingBodyKind::Func(m),
                        subst: env.clone(),
                        mono_depth: depth + 1,
                    });
                    sig
                } else if requirement.body.is_some() {
                    synthesize_default(self)?
                } else {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "missing method '{}' required by interface '{iface_name}'",
                            required.name
                        ),
                    ));
                }
            } else if let Some(sig) =
                self.attached_method(ty, &required.name, mid, scopes, depth + 1, span)?
            {
                sig
            } else if requirement.body.is_some() {
                synthesize_default(self)?
            } else {
                return Err(CompileError::new(
                    span,
                    format!(
                        "missing method '{}' required by interface '{iface_name}'",
                        required.name
                    ),
                ));
            };
            if matches!(ty, Type::Struct(id) if self.types.structs[id.0].drop_fn == Some(sig.id.0))
            {
                return Err(CompileError::new(
                    span,
                    "cannot bind RAII destructor 'drop' as an interface method",
                ));
            }
            let self_mode = required.self_mode.map(|sp| match sp {
                SelfParam::Val => ParamMode::Val,
                SelfParam::Var => ParamMode::Var,
                SelfParam::Move => ParamMode::Move,
            });
            let req_params = self_mode
                .map(|mode| (mode, ty))
                .into_iter()
                .chain(required.params);
            let has_self = sig.params.first().is_some_and(|p| p.1 == "self");
            if sig.is_variadic != required.is_variadic
                || has_self != self_mode.is_some()
                || sig.return_type != required.return_type
                || !req_params.eq(sig.params.iter().map(|(mode, _, ty)| (*mode, *ty)))
            {
                return Err(CompileError::new(
                    span,
                    format!(
                        "signature mismatch for interface method '{iface_name}.{}'",
                        required.name
                    ),
                ));
            }
            signatures.push(sig);
        }
        self.impls
            .resolved
            .insert((ty, iface), (mid, public, signatures));
        if iface == ORD {
            self.impls.super_bounds.push((ty, EQ, mid, span));
        } else {
            for sup in &iface_decl.supers {
                self.impls
                    .bounds
                    .push((ty, sup.clone(), iface_mod, iface_env.clone()));
            }
        }
        Ok(())
    }
}
