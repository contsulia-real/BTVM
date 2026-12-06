use super::*;
use crate::types::{IfaceDef, IfaceMethodDef};

mod builtins;
pub(super) use builtins::*;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct GenericIfaceId(pub(super) usize);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct IfaceMonoKey(GenericIfaceId, Vec<MonoArg>);

fn mentions_self(ty: &TypeRef) -> bool {
    ty.single_name() == Some("Self")
        || ty
            .generics
            .iter()
            .any(|a| matches!(a, TypeArg::Type(t) if mentions_self(t)))
}

fn object_safe(decl: &InterfaceDecl) -> bool {
    decl.methods.iter().all(|m| {
        matches!(m.self_param, Some(SelfParam::Val | SelfParam::Var))
            && m.generics.is_empty()
            && !mentions_self(&m.return_type)
            && m.params.iter().all(|p| !mentions_self(&p.ty))
    })
}

pub(super) fn is_iface_path(tr: &TypeRef, mid: ModuleId, scopes: &[ModScope]) -> bool {
    matches!(
        resolve_type_path(&tr.path, mid, scopes, true, tr.span),
        Ok(Type::IfaceView(..))
    ) || matches!(
        resolve_generic_type_path(&tr.path, mid, scopes, tr.span),
        Ok(GenericTypeTemplate::Interface(_))
    )
}

pub(super) fn view_qualified_type(
    ty: Type,
    tr: &TypeRef,
    checker: &Checker<'_>,
) -> Result<Type, CompileError> {
    if let Type::IfaceView(id, is_var) = ty {
        let iface = &checker.types.ifaces[id.0];
        if !iface.object_safe {
            return Err(CompileError::new(
                tr.span,
                format!("interface `{}` is not object-safe", iface.name),
            ));
        }
        return Ok(Type::IfaceView(id, is_var || tr.is_var));
    }
    if tr.is_var {
        if matches!(ty, Type::Ptr(_)) {
            return Err(CompileError::new(
                tr.span,
                "use `var ptr<T>` for a mutable pointer type",
            ));
        }
        return Err(CompileError::new(
            tr.span,
            "`var` modifier requires a pointer or interface view",
        ));
    }
    Ok(ty)
}

pub(super) fn resolve_iface(
    tr: &TypeRef,
    cur_mod: ModuleId,
    scopes: &[ModScope],
    checker: &mut Checker<'_>,
    subst: &SubstEnv,
    depth: usize,
) -> Result<IfaceId, CompileError> {
    if let Ok(Type::IfaceView(id, _)) = resolve_type_path(&tr.path, cur_mod, scopes, false, tr.span)
    {
        if tr.generics.is_empty() {
            return Ok(id);
        }
        return Err(CompileError::new(
            tr.span,
            "non-generic interface does not accept type arguments",
        ));
    }
    let Ok(GenericTypeTemplate::Interface(template)) =
        resolve_generic_type_path(&tr.path, cur_mod, scopes, tr.span)
    else {
        return Err(CompileError::new(
            tr.span,
            format!("expected visible interface, found `{}`", tr.path.join(".")),
        ));
    };
    let (owner, decl) = checker.generic_ifaces[template.0];
    let args = resolve_mono_args(
        &decl.generics,
        owner,
        &tr.generics,
        cur_mod,
        scopes,
        checker,
        subst,
        false,
        depth,
        tr.span,
    )?;
    checker.instantiate_iface(template, args, scopes, depth, tr.span)
}

impl<'ast> Checker<'ast> {
    pub(super) fn register_iface(
        &mut self,
        mid: ModuleId,
        scope: &mut ModScope,
        decl: &'ast InterfaceDecl,
    ) -> Result<(), CompileError> {
        if scope.own_types.contains_key(&decl.name)
            || scope.own_generic_types.contains_key(&decl.name)
            || is_reserved_type_name(&decl.name)
        {
            return Err(CompileError::new(
                decl.span,
                format!("duplicate or reserved type name '{}'", decl.name),
            ));
        }
        let mut names = HashSet::new();
        for method in &decl.methods {
            if !names.insert(method.name.as_str()) {
                return Err(CompileError::new(
                    method.span,
                    format!("duplicate interface method '{}'", method.name),
                ));
            }
        }
        if decl.generics.is_empty() {
            let id = self.new_iface(mid, decl, SubstEnv::empty(), decl.name.clone());
            let ty = Type::IfaceView(id, false);
            scope.own_types.insert(decl.name.clone(), (ty, decl.is_pub));
            scope
                .visible_types
                .insert(decl.name.clone(), Binding::Unique(ty));
            if decl.is_pub {
                scope
                    .export_types
                    .insert(decl.name.clone(), Binding::Unique(ty));
            }
        } else {
            let id = GenericIfaceId(self.generic_ifaces.len());
            self.generic_ifaces.push((mid, decl));
            let template = GenericTypeTemplate::Interface(id);
            scope
                .own_generic_types
                .insert(decl.name.clone(), (template, decl.is_pub));
            scope
                .visible_generic_types
                .insert(decl.name.clone(), Binding::Unique(template));
            if decl.is_pub {
                scope
                    .export_generic_types
                    .insert(decl.name.clone(), Binding::Unique(template));
            }
        }
        Ok(())
    }

    pub(super) fn new_iface(
        &mut self,
        mid: ModuleId,
        decl: &'ast InterfaceDecl,
        subst: SubstEnv,
        name: String,
    ) -> IfaceId {
        let id = IfaceId(self.types.ifaces.len());
        self.types.ifaces.push(IfaceDef {
            id,
            owner_mod: mid.0,
            is_pub: decl.is_pub,
            name,
            methods: Vec::new(),
            object_safe: object_safe(decl),
        });
        self.iface_decls.push((mid, decl, subst));
        id
    }

    pub(super) fn instantiate_iface(
        &mut self,
        template: GenericIfaceId,
        args: Vec<MonoArg>,
        scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<IfaceId, CompileError> {
        let key = IfaceMonoKey(template, args);
        if let Some(id) = self.iface_mono_cache.get(&key) {
            return Ok(*id);
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic interface instantiation depth limit exceeded",
            ));
        }
        let (mid, decl) = self.generic_ifaces[template.0];
        let subst = build_subst_from_mono(&decl.generics, &key.1, mid, scopes, self)?;
        let name = format_mono_name(&decl.name, &key.1, &self.types);
        let id = self.new_iface(mid, decl, subst, name);
        self.types.set_iface_origin(id, template.0, key.1.clone());
        self.iface_mono_cache.insert(key, id);
        self.populate_iface(id, scopes, depth + 1)?;
        Ok(id)
    }

    pub(super) fn populate_iface(
        &mut self,
        id: IfaceId,
        scopes: &[ModScope],
        depth: usize,
    ) -> Result<(), CompileError> {
        if self.types.ifaces[id.0].object_safe {
            let methods = self.iface_signature(id, Type::IfaceView(id, false), scopes, depth)?;
            self.types.ifaces[id.0].methods = methods;
        }
        Ok(())
    }

    pub(super) fn iface_signature(
        &mut self,
        id: IfaceId,
        target: Type,
        scopes: &[ModScope],
        depth: usize,
    ) -> Result<Vec<IfaceMethodDef>, CompileError> {
        (0..self.iface_decls[id.0].1.methods.len())
            .map(|idx| self.iface_method_signature(id, target, idx, scopes, depth))
            .collect()
    }

    pub(super) fn iface_method_signature(
        &mut self,
        id: IfaceId,
        target: Type,
        idx: usize,
        scopes: &[ModScope],
        depth: usize,
    ) -> Result<IfaceMethodDef, CompileError> {
        let (mid, decl, mut subst) = self.iface_decls[id.0].clone();
        subst.types.insert("Self".into(), target);
        let method = &decl.methods[idx];
        let params = method
            .params
            .iter()
            .map(|param| {
                resolve_type(&param.ty, mid, scopes, self, &subst, false, depth)
                    .map(|ty| (param.mode, param_type(&mut self.types, param, ty)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let return_type =
            resolve_type(&method.return_type, mid, scopes, self, &subst, false, depth)?;
        Ok(IfaceMethodDef {
            name: method.name.clone(),
            self_mode: method.self_param,
            is_variadic: method.params.last().is_some_and(|p| p.is_variadic),
            params,
            return_type,
        })
    }
}

pub(super) fn validate_decl_bounds(
    program: &Program,
    mid: ModuleId,
    scopes: &[ModScope],
    checker: &mut Checker<'_>,
) -> Result<(), CompileError> {
    let validate = |bound: &TypeRef| {
        if bound.is_var || bound.nullable {
            return Err(CompileError::new(
                bound.span,
                "interface bound cannot have type modifiers",
            ));
        }
        let arity = if matches!(
            resolve_type_path(&bound.path, mid, scopes, true, bound.span),
            Ok(Type::IfaceView(..))
        ) {
            0
        } else if let Ok(GenericTypeTemplate::Interface(id)) =
            resolve_generic_type_path(&bound.path, mid, scopes, bound.span)
        {
            checker.generic_ifaces[id.0].1.generics.len()
        } else {
            return Err(CompileError::new(
                bound.span,
                format!(
                    "expected visible interface, found `{}`",
                    bound.path.join(".")
                ),
            ));
        };
        if bound.generics.len() != arity {
            return Err(CompileError::new(
                bound.span,
                format!(
                    "interface `{}` requires {arity} generic argument(s)",
                    bound.path.join(".")
                ),
            ));
        }
        Ok(())
    };
    let params = |generics: &[GenericParam]| {
        for p in generics {
            if let GenericParam::Type { bounds, .. } = p {
                for b in bounds {
                    validate(b)?;
                }
            }
        }
        Ok::<(), CompileError>(())
    };
    for item in &program.items {
        match item {
            TopItem::Func(d) => params(&d.generics)?,
            TopItem::Struct(d) => {
                params(&d.generics)?;
                for b in &d.implements {
                    validate(b)?;
                }
                for m in &d.methods {
                    params(&m.generics)?;
                }
            }
            TopItem::Enum(d) => {
                params(&d.generics)?;
                for b in &d.implements {
                    validate(b)?;
                }
            }
            TopItem::Extend(d) => {
                params(&d.generics)?;
                validate(&d.iface)?;
                for m in &d.methods {
                    params(&m.generics)?;
                }
            }
            TopItem::Interface(d) => {
                params(&d.generics)?;
                for s in &d.supers {
                    validate(s)?;
                }
                for m in &d.methods {
                    params(&m.generics)?;
                }
            }
            TopItem::TypeAlias(d) => params(&d.generics)?,
            _ => {}
        }
    }
    for item in &program.items {
        if let TopItem::Interface(d) = item {
            validate_generic_params(&d.generics, &[], mid, scopes, checker)?;
            for method in &d.methods {
                validate_generic_params(&method.generics, &d.generics, mid, scopes, checker)?;
            }
        }
    }
    Ok(())
}

pub(super) fn validate_super_iface_cycles(
    scopes: &[ModScope],
    checker: &Checker<'_>,
) -> Result<(), CompileError> {
    fn dfs(
        node: (bool, usize),
        scopes: &[ModScope],
        checker: &Checker<'_>,
        state: &mut HashMap<(bool, usize), u8>,
    ) -> Result<(), CompileError> {
        match state.get(&node).copied() {
            Some(2) => return Ok(()),
            Some(1) => return Ok(()),
            _ => {}
        }
        state.insert(node, 1);
        let (mid, decl) = if node.0 {
            checker.generic_ifaces[node.1]
        } else {
            let (m, d, _) = &checker.iface_decls[node.1];
            (*m, *d)
        };
        for sup in &decl.supers {
            let next = if !node.0 && node.1 == ORD.0 {
                Some((false, EQ.0))
            } else if let Ok(Type::IfaceView(id, _)) =
                resolve_type_path(&sup.path, mid, scopes, true, sup.span)
            {
                Some((false, id.0))
            } else if let Ok(GenericTypeTemplate::Interface(gid)) =
                resolve_generic_type_path(&sup.path, mid, scopes, sup.span)
            {
                Some((true, gid.0))
            } else {
                None
            };
            if let Some(nxt) = next {
                if state.get(&nxt).copied() == Some(1) {
                    return Err(checker.attach_mod_err(
                        mid,
                        CompileError::new(
                            sup.span,
                            format!("cyclic super-interface hierarchy involving '{}'", decl.name),
                        ),
                    ));
                }
                dfs(nxt, scopes, checker, state)?;
            }
        }
        state.insert(node, 2);
        Ok(())
    }

    let mut state = HashMap::new();
    for i in 0..checker.iface_decls.len() {
        dfs((false, i), scopes, checker, &mut state)?;
    }
    for i in 0..checker.generic_ifaces.len() {
        dfs((true, i), scopes, checker, &mut state)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{check, check_modules};

    #[test]
    fn interface_names_follow_import_visibility_and_shadow_the_prelude() {
        let lib = "pub interface From<T> { func get(self) -> T }
interface Hidden { func read(self) -> i27 }";
        let facade = "pub use lib.From as Getter";
        let entry = "use facade.*
func accept(g: Getter<i27>) -> i27 { return g.get() }
func main() -> i27 { return 0 }";
        let program = check_modules(entry, &[("lib", lib), ("facade", facade)]).unwrap();
        assert!(program.types.vtables.is_empty());
        let direct = "use lib.From
func accept(g: From<i27>) -> i27 { return g.get() }
func main() -> i27 { return 0 }";
        check_modules(direct, &[("lib", lib)]).unwrap();
        let private = "use lib.Hidden
func main() -> i27 { return 0 }";
        assert!(
            check_modules(private, &[("lib", lib)])
                .unwrap_err()
                .message
                .contains("private")
        );
    }

    #[test]
    fn only_object_safe_methods_allow_interface_value_types() {
        for method in [
            "func make() -> i27",
            "func own(move self) -> unit",
            "func same(self, x: list<Self>) -> unit",
            "func make(self) -> Result<Self, Error>",
            "func id<T>(self, x: T) -> T",
        ] {
            let src = format!(
                "interface I {{ {method} }}
func accept(x: I) -> unit {{}}
func main() -> i27 {{ return 0 }}"
            );
            let err = check(&src).unwrap_err();
            assert!(err.message.contains("object-safe"), "{err}");
        }
        let err = check(
            "func bad<T: Missing>(x: T) -> T { return x }
func main() -> i27 { return 0 }",
        )
        .unwrap_err();
        assert!(err.message.contains("interface"), "{err}");
    }
}
