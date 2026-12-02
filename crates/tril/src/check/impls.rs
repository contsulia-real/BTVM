use super::*;
use crate::types::IfaceId;

#[derive(Clone)]
struct MethodTemplate<'ast> {
    owner: ModuleId,
    target: Type,
    iface: IfaceId,
    index: usize,
    decl: &'ast FuncDecl,
    env: SubstEnv,
}

#[derive(Default)]
pub(super) struct ImplTable<'ast> {
    // Attached implementations have the same visibility as the implementing type.
    attached: HashMap<Type, (ModuleId, &'ast [TypeRef])>,
    extensions: Vec<(ModuleId, &'ast ExtendDecl)>,
    resolved: HashMap<(Type, IfaceId), (ModuleId, bool, Vec<FuncSig>)>,
    builtin_display: HashSet<Type>,
    generic_methods: HashMap<(Type, IfaceId, usize), MethodTemplate<'ast>>,
    resolving: HashSet<Type>,
    checked: HashSet<Type>,
    applied_extensions: HashSet<(Type, usize)>,
    pub(super) pending_types: Vec<(Type, Span)>,
    bounds: Vec<(Type, TypeRef, ModuleId, SubstEnv)>,
}

impl<'ast> Checker<'ast> {
    // Materialize primitive methods on demand so programs only emit the formatters they use.
    fn ensure_display_method(&mut self, ty: Type) {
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
            span,
            source_file: None,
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
        if iface == DISPLAY {
            self.ensure_display_method(ty);
        }
        self.ensure_impls(ty, scopes, depth, span)?;
        if let Some((owner, public, methods)) = self.impls.resolved.get(&(ty, iface)) {
            if *public || *owner == mid {
                return Ok(methods.clone());
            }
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
        let display_visible = matches!(scopes[mid.0].visible_types.get("Display"),
            Some(Binding::Unique(Type::IfaceView(id, false))) if *id == DISPLAY);
        self.ensure_impls(ty, scopes, depth, span)?;
        let mut found: Option<&FuncSig> = None;
        for ((target, iface), (owner, public, methods)) in &self.impls.resolved {
            if *target != ty
                || (!*public && *owner != mid)
                || (*iface == DISPLAY
                    && (!display_visible || self.impls.builtin_display.contains(&ty)))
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
        if let Some(method) = found {
            if !(display_visible
                && name == "fmt"
                && !is_static
                && arg_count == 1
                && (method.is_variadic || method.params.len() != 1))
            {
                return Ok(Some(method.clone()));
            }
        }
        if display_visible && name == "fmt" && !is_static {
            self.ensure_display_method(ty);
            if self.impls.builtin_display.contains(&ty) {
                return Ok(Some(self.impls.resolved[&(ty, DISPLAY)].2[0].clone()));
            }
        }
        Ok(None)
    }

    fn ensure_impls(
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

    fn try_apply_extension(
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
    fn register_impl(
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
                let decl = body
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
                    })
                    .ok_or_else(|| {
                        CompileError::new(
                            span,
                            format!(
                                "missing generic method '{}' required by interface '{iface_name}'",
                                requirement.name
                            ),
                        )
                    })?;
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
                        decl,
                        env: env.clone(),
                    },
                );
                continue;
            }
            let required = self.iface_method_signature(iface, ty, index, scopes, depth + 1)?;

            let sig = if let Some(methods) = body {
                let m = methods
                    .iter()
                    .find(|m| m.name == required.name)
                    .ok_or_else(|| {
                        CompileError::new(
                            span,
                            format!(
                                "missing method '{}' required by interface '{iface_name}'",
                                required.name
                            ),
                        )
                    })?;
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
                let sig =
                    self.register_method_sig(mid, scopes, ty, &recv, m, "__impl", env, depth + 1)?;
                self.mono_worklist.push_back(PendingMonoBody {
                    mod_id: mid,
                    id: sig.id,
                    sig: sig.clone(),
                    decl: m,
                    subst: env.clone(),
                    mono_depth: depth + 1,
                });
                sig
            } else {
                self.attached_method(ty, &required.name, mid, scopes, depth + 1, span)?
                    .ok_or_else(|| {
                        CompileError::new(
                            span,
                            format!(
                                "missing method '{}' required by interface '{iface_name}'",
                                required.name
                            ),
                        )
                    })?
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
        Ok(())
    }

    fn attached_method(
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
        if let Type::Struct(sid) = ty {
            if let Some((template, args)) = self.types.struct_origin(sid) {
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
    fn method_shape(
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
    fn instantiate_iface_method(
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
        for (p, a) in method.decl.generics.iter().zip(args) {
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
        self.queue_bounds(&method.decl.generics, method.owner, &env);
        let recv = sanitize_symbol(&self.types.type_name(method.target));
        let sig = self.register_method_sig(
            method.owner,
            scopes,
            method.target,
            &recv,
            method.decl,
            "__impl",
            &env,
            depth + 1,
        )?;
        self.func_mono_cache.insert(key, sig.clone());
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: method.owner,
            id: sig.id,
            sig: sig.clone(),
            decl: method.decl,
            subst: env,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }
}

impl<'ast> FnChecker<'_, 'ast> {
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn call_generic_iface_method(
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
                && m.decl.name == name
                && m.decl.self_param.is_some() == recv.is_some()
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
        let self_tr = TypeRef {
            path: vec!["Self".into()],
            is_var: false,
            nullable: false,
            generics: Vec::new(),
            span,
        };
        let arg_refs = args.iter().collect::<Vec<_>>();
        self.check_generic_call_inferred(
            name,
            method.owner,
            &decl.generics,
            decl.self_param.map(|sp| (sp, &self_tr)),
            &decl.params,
            &decl.return_type,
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
