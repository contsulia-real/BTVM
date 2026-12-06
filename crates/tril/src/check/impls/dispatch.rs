use super::super::*;
use super::MethodTemplate;

impl<'ast> Checker<'ast> {
    pub(super) fn attached_method(
        &mut self,
        ty: Type,
        name: &str,
        mid: ModuleId,
        scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<Option<FuncSig>, CompileError> {
        let key = (ty, name.to_string());
        if let Some(sig) = self
            .methods
            .get(&key)
            .or_else(|| self.static_methods.get(&key))
        {
            return Ok(Some(sig.clone()));
        }
        if let Type::Struct(sid) = ty
            && let Some((template, args)) = self.types.struct_origin(sid)
        {
            let (_, decl) = self.generic_structs[template];
            if let Some(idx) = decl
                .methods
                .iter()
                .position(|m| m.name == name && m.generics.is_empty())
            {
                let args = args.to_vec();
                return self
                    .instantiate_struct_method(
                        GenericStructId(template),
                        idx,
                        &args,
                        Vec::new(),
                        sid,
                        scopes,
                        depth,
                        span,
                    )
                    .map(Some);
            }
        }
        if let Some(binding) = scopes[mid.0].visible_ext_methods.get(&key) {
            return binding.resolve(span).map(Some);
        }
        for ((_, method), binding) in &scopes[mid.0].visible_generic_exts {
            if method != name {
                continue;
            }
            let id = binding.resolve(span)?;
            let (owner, decl) = self.generic_exts[id.0];
            let mut env = SubstEnv::empty();
            if unify_type_ref(
                decl.receiver.as_ref().expect("extension receiver"),
                ty,
                owner,
                scopes,
                &decl.generics,
                &mut env,
                &mut HashSet::new(),
                self,
                false,
                span,
            )
            .is_err()
            {
                continue;
            }
            let args = decl
                .generics
                .iter()
                .map(|gp| match gp {
                    GenericParam::Type { name, .. } => {
                        env.types.get(name).copied().map(MonoArg::Type)
                    }
                    GenericParam::Const { name, .. } => {
                        env.consts.get(name).map(|(n, _)| MonoArg::Const(*n))
                    }
                })
                .collect::<Option<Vec<_>>>();
            if let Some(args) = args {
                return self
                    .instantiate_ext_method(id, args, scopes, depth, span)
                    .map(Some);
            }
        }
        Ok(None)
    }
}

impl Checker<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn method_shape(
        &mut self,
        receiver: Option<SelfParam>,
        generics: &[GenericParam],
        params: &[Param],
        ret: &TypeRef,
        mid: ModuleId,
        scopes: &[ModScope],
        env: &SubstEnv,
    ) -> Result<Vec<String>, CompileError> {
        let mut shape = vec![format!("{receiver:?}")];
        for generic in generics {
            match generic {
                GenericParam::Type { bounds, .. } => {
                    let mut normalized = bounds
                        .iter()
                        .map(|tr| self.signature_type(tr, generics, mid, scopes, env))
                        .collect::<Result<Vec<_>, _>>()?;
                    normalized.sort();
                    shape.push(format!("type {normalized:?}"));
                }
                GenericParam::Const { .. } => {
                    shape.push(format!(
                        "const {:?}",
                        resolve_const_param_type(generic, mid, scopes, self)?
                    ));
                }
            }
        }
        for p in params {
            shape.push(format!(
                "{:?} {}",
                p.mode,
                self.signature_type(&p.ty, generics, mid, scopes, env)?
            ));
        }
        shape.push(self.signature_type(ret, generics, mid, scopes, env)?);
        Ok(shape)
    }

    // Compare method templates modulo parameter renaming and module-local type aliases.
    fn signature_type(
        &mut self,
        tr: &TypeRef,
        generics: &[GenericParam],
        mid: ModuleId,
        scopes: &[ModScope],
        env: &SubstEnv,
    ) -> Result<String, CompileError> {
        if let Some(name) = tr.single_name() {
            if let Some(i) = generics
                .iter()
                .position(|p| generic_param_name(p).0 == name)
            {
                return Ok(format!("param {i} {} {}", tr.is_var, tr.nullable));
            }
            if let Some((v, _)) = env.consts.get(name) {
                return Ok(format!("const {v}"));
            }
        }
        if tr.generics.is_empty() {
            if is_iface_path(tr, mid, scopes) && !tr.is_var {
                let id = resolve_iface(tr, mid, scopes, self, env, 0)?;
                return Ok(format!("interface {id:?}"));
            }
            let t = resolve_type(tr, mid, scopes, self, env, false, 0)?;
            return Ok(format!("type {t:?}"));
        }
        let name = match tr.single_name() {
            Some(s @ ("ptr" | "vec" | "list" | "Result")) => s.to_owned(),
            _ => format!(
                "{:?}",
                resolve_generic_type_path(&tr.path, mid, scopes, tr.span)?
            ),
        };
        let mut args = Vec::new();
        for a in &tr.generics {
            args.push(match a {
                TypeArg::ConstInt(v, _) => format!("const {v}"),
                TypeArg::Type(t) => self.signature_type(t, generics, mid, scopes, env)?,
            });
        }
        Ok(format!("{name} {args:?} {} {}", tr.is_var, tr.nullable))
    }
}

impl<'ast> Checker<'ast> {
    pub(super) fn instantiate_iface_method(
        &mut self,
        method: MethodTemplate<'ast>,
        args: Vec<MonoArg>,
        scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let key = FuncMonoKey::IfaceMethod(method.target, method.iface, method.index, args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "interface method instantiation depth limit exceeded",
            ));
        }
        let mut env = method.env;
        for (p, a) in method.decl.generics().iter().zip(args) {
            match (p, a) {
                (GenericParam::Type { name, .. }, MonoArg::Type(ty)) => {
                    env.types.insert(name.clone(), ty);
                }
                (GenericParam::Const { name, .. }, MonoArg::Const(v)) => {
                    let ty = resolve_const_param_type(p, method.owner, scopes, self)?;
                    env.consts.insert(name.clone(), (v, ty));
                }
                _ => unreachable!("generic argument kinds checked by inference"),
            }
        }
        self.queue_bounds(method.decl.generics(), method.owner, &env);
        let recv = sanitize_symbol(&self.types.type_name(method.target));
        let is_pub = match method.decl {
            PendingBodyKind::Func(d) => d.is_pub,
            PendingBodyKind::IfaceDefault(_) => true,
        };
        let sig = self.register_method_sig_parts(
            method.owner,
            scopes,
            method.target,
            &recv,
            method.decl.name(),
            is_pub,
            method.decl.self_param(),
            method.decl.params(),
            method.decl.return_type(),
            "__impl",
            &env,
            depth + 1,
        )?;
        self.func_mono_cache.insert(key, sig.clone());
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: method.owner,
            id: sig.id,
            sig: sig.clone(),
            kind: method.decl,
            subst: env,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }
}

impl<'ast> FnChecker<'_, 'ast> {
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(in crate::check) fn call_generic_iface_method(
        &mut self,
        ty: Type,
        name: &str,
        recv: Option<(&Expr, &TypedExpr)>,
        args: &[Expr],
        generics: &[TypeArg],
        hint: Option<Type>,
        span: Span,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let scopes = self.all_scopes;
        let depth = self.mono_depth;
        self.checker.ensure_impls(ty, scopes, depth, span)?;
        let mut candidates = self.checker.impls.generic_methods.values().filter(|m| {
            m.target == ty
                && m.decl.name() == name
                && m.decl.self_param().is_some() == recv.is_some()
                && (m.owner.0 == self.scope.mod_id || self.checker.impls.resolved[&(ty, m.iface)].1)
        });
        let Some(method) = candidates.next().cloned() else {
            return Ok(None);
        };
        if candidates.next().is_some() {
            return Err(CompileError::new(
                span,
                format!("ambiguous generic interface method '{name}'"),
            ));
        }
        let decl = method.decl;
        let self_tr = TypeRef::simple("Self", span);
        let arg_refs = args.iter().collect::<Vec<_>>();
        self.check_generic_call_inferred(
            name,
            method.owner,
            decl.generics(),
            decl.self_param().map(|sp| (sp, &self_tr)),
            decl.params(),
            decl.return_type(),
            method.env.clone(),
            generics,
            &arg_refs,
            recv.map(|(r, t)| (r, t.clone())),
            hint,
            span,
            |checker, args, span| {
                checker.instantiate_iface_method(method, args, scopes, depth, span)
            },
        )
        .map(Some)
    }
}
