//! Name resolution, multi-module visibility, ownership/move/drop, borrow checking, pointers & asm.

use std::collections::{HashMap, HashSet};

use btvm::core::decode_balanced_int;

use crate::ast::*;
use crate::btf_lit::parse_decimal_btf;
use crate::diag::CompileError;
use crate::hir::*;
use crate::module::{LoadedGraph, LoadedModule, ModuleId, ResolvedUseKind};
use crate::span::Span;
use crate::types::{
    EnumDef, EnumId, EnumVariantDef, FieldDef, StructDef, StructId, Type, TypeRegistry, VecId,
};

#[derive(Clone)]
struct VarEntry {
    id: VarId,
    ty: Type,
    is_var: bool,
    is_global: bool,
    is_move_param: bool,
}

#[derive(Clone)]
struct FuncSig {
    id: FuncId,
    owner_mod: usize,
    is_pub: bool,
    symbol: String,
    params: Vec<(ParamMode, String, Type)>,
    return_type: Type,
}

#[derive(Clone, Debug)]
struct ActiveBorrow {
    path: PlacePath,
    exclusive: bool,
    reason: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PathStep {
    Field(usize),
    ConstIndex(u32),
    DynIndex,
}

#[derive(Clone, Debug)]
struct PlacePath {
    root: (VarId, bool),
    steps: Vec<PathStep>,
}

fn paths_overlap(a: &PlacePath, b: &PlacePath) -> bool {
    if a.root != b.root {
        return false;
    }
    for (sa, sb) in a.steps.iter().zip(&b.steps) {
        match (sa, sb) {
            (PathStep::Field(f1), PathStep::Field(f2)) => {
                if f1 != f2 {
                    return false;
                }
            }
            (PathStep::ConstIndex(i1), PathStep::ConstIndex(i2)) => {
                if i1 != i2 {
                    return false;
                }
            }
            (PathStep::DynIndex, PathStep::ConstIndex(_) | PathStep::DynIndex)
            | (PathStep::ConstIndex(_), PathStep::DynIndex) => {}
            _ => return false,
        }
    }
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InitState {
    must: HashSet<VarId>,
    may: HashSet<VarId>,
    must_live: HashSet<VarId>,
    may_live: HashSet<VarId>,
}

impl InitState {
    fn new() -> Self {
        Self {
            must: HashSet::new(),
            may: HashSet::new(),
            must_live: HashSet::new(),
            may_live: HashSet::new(),
        }
    }

    fn mark_init(&mut self, id: VarId) {
        self.must.insert(id);
        self.may.insert(id);
        self.must_live.insert(id);
        self.may_live.insert(id);
    }

    fn mark_moved(&mut self, id: VarId) {
        self.must_live.remove(&id);
        self.may_live.remove(&id);
    }

    fn intersect(&self, other: &Self) -> Self {
        Self {
            must: self.must.intersection(&other.must).copied().collect(),
            may: self.may.union(&other.may).copied().collect(),
            must_live: self
                .must_live
                .intersection(&other.must_live)
                .copied()
                .collect(),
            may_live: self.may_live.union(&other.may_live).copied().collect(),
        }
    }

    fn join_all(states: &[InitState]) -> Self {
        assert!(!states.is_empty());
        let mut acc = states[0].clone();
        for s in &states[1..] {
            acc = acc.intersect(s);
        }
        acc
    }

    fn retain_below(&mut self, limit: usize) {
        self.must.retain(|id| id.0 < limit);
        self.may.retain(|id| id.0 < limit);
        self.must_live.retain(|id| id.0 < limit);
        self.may_live.retain(|id| id.0 < limit);
    }
}

#[derive(Clone, Default)]
struct LoopFlow {
    break_inits: Vec<InitState>,
    continue_inits: Vec<InitState>,
}

#[derive(Clone)]
enum Binding<T> {
    Unique(T),
    Ambiguous(String),
}

impl<T: Clone> Binding<T> {
    fn resolve(&self, span: Span) -> Result<T, CompileError> {
        match self {
            Binding::Unique(v) => Ok(v.clone()),
            Binding::Ambiguous(msg) => Err(CompileError::new(span, msg.clone())),
        }
    }
}

trait SameTarget {
    fn same_target(&self, other: &Self) -> bool;
}

impl SameTarget for Type {
    fn same_target(&self, other: &Self) -> bool {
        self == other
    }
}

impl SameTarget for ModuleId {
    fn same_target(&self, other: &Self) -> bool {
        self == other
    }
}

impl SameTarget for FuncSig {
    fn same_target(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl SameTarget for VarEntry {
    fn same_target(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

fn insert_binding<T: Clone + SameTarget>(
    map: &mut HashMap<String, Binding<T>>,
    key: String,
    val: T,
    ambig_msg: String,
) {
    match map.get_mut(&key) {
        None => {
            map.insert(key, Binding::Unique(val));
        }
        Some(existing) => match existing {
            Binding::Unique(prev) if prev.same_target(&val) => {}
            _ => {
                *existing = Binding::Ambiguous(ambig_msg);
            }
        },
    }
}

fn insert_ext_binding(
    map: &mut HashMap<(Type, String), Binding<FuncSig>>,
    key: (Type, String),
    val: FuncSig,
    ambig_msg: String,
) {
    match map.get_mut(&key) {
        None => {
            map.insert(key, Binding::Unique(val));
        }
        Some(existing) => match existing {
            Binding::Unique(prev) if prev.id == val.id => {}
            _ => {
                *existing = Binding::Ambiguous(ambig_msg);
            }
        },
    }
}

#[derive(Clone, Default)]
struct ModScope {
    mod_id: usize,
    own_types: HashMap<String, (Type, bool)>,
    own_funcs: HashMap<String, (FuncSig, bool)>,
    own_globals: HashMap<String, (VarEntry, bool)>,
    own_ext_methods: HashMap<(Type, String), (FuncSig, bool)>,
    export_types: HashMap<String, Binding<Type>>,
    export_funcs: HashMap<String, Binding<FuncSig>>,
    export_globals: HashMap<String, Binding<VarEntry>>,
    export_ext_methods: HashMap<(Type, String), Binding<FuncSig>>,
    export_modules: HashMap<String, Binding<ModuleId>>,
    visible_types: HashMap<String, Binding<Type>>,
    visible_funcs: HashMap<String, Binding<FuncSig>>,
    visible_globals: HashMap<String, Binding<VarEntry>>,
    visible_ext_methods: HashMap<(Type, String), Binding<FuncSig>>,
    visible_modules: HashMap<String, Binding<ModuleId>>,
    imported_full_mods: HashMap<Vec<String>, ModuleId>,
}

struct PendingMethod<'a> {
    mod_id: ModuleId,
    id: FuncId,
    sig: FuncSig,
    decl: &'a FuncDecl,
}

struct PendingTopFunc<'a> {
    mod_id: ModuleId,
    id: FuncId,
    sig: FuncSig,
    decl: &'a FuncDecl,
}

pub fn check_program(program: &Program) -> Result<TypedProgram, CompileError> {
    let graph = LoadedGraph {
        modules: vec![LoadedModule {
            id: ModuleId(0),
            path: Vec::new(),
            display_name: "<entry>".to_string(),
            program: program.clone(),
            imports: Vec::new(),
        }],
        topo_order: vec![ModuleId(0)],
        entry_id: ModuleId(0),
    };
    check_loaded_graph(&graph)
}

pub fn check_loaded_graph(graph: &LoadedGraph) -> Result<TypedProgram, CompileError> {
    let mut scopes: Vec<ModScope> = graph
        .modules
        .iter()
        .map(|m| ModScope {
            mod_id: m.id.0,
            ..ModScope::default()
        })
        .collect();
    let mut checker = Checker {
        types: TypeRegistry::new(),
        globals: Vec::new(),
        funcs: Vec::new(),
        methods: HashMap::new(),
        static_methods: HashMap::new(),
    };

    for scope in &mut scopes {
        scope.visible_types.insert(
            "Error".into(),
            Binding::Unique(Type::Struct(checker.types.error_struct)),
        );
    }
    // Pass 0a: Register composite type names (struct & enum) per module in topological order,
    // and populate type & submodule imports (`use` / `pub use`).
    let mut struct_decls: Vec<(StructId, ModuleId, &StructDecl)> = Vec::new();
    let mut enum_decls: Vec<(EnumId, ModuleId, &EnumDecl)> = Vec::new();

    for &mid in &graph.topo_order {
        let lmod = &graph.modules[mid.0];
        for item in &lmod.program.items {
            match item {
                TopItem::Struct(decl) => {
                    if scopes[mid.0].own_types.contains_key(&decl.name)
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
                    struct_decls.push((sid, mid, decl));
                }
                TopItem::Enum(decl) => {
                    if scopes[mid.0].own_types.contains_key(&decl.name)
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
                    let mut seen_v = HashSet::new();
                    for (vidx, vdecl) in decl.variants.iter().enumerate() {
                        if !seen_v.insert(vdecl.name.as_str()) {
                            return Err(CompileError::new(
                                vdecl.span,
                                format!(
                                    "duplicate variant '{}' in enum '{}'",
                                    vdecl.name, decl.name
                                ),
                            ));
                        }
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
                    enum_decls.push((eid, mid, decl));
                }
                TopItem::Use(_) | TopItem::Func(_) | TopItem::Binding(_) => {}
            }
        }

        // Import types & module bindings from already-processed dependency modules (`topo_order`).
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
                    if let Some(binding) = target_scope.export_types.get(name) {
                        let ty = binding.resolve(imp.span)?;
                        let bind_name = alias.as_deref().unwrap_or(name).to_string();
                        if is_reserved_type_name(&bind_name) {
                            return Err(CompileError::new(
                                imp.span,
                                format!(
                                    "imported alias '{bind_name}' conflicts with built-in type"
                                ),
                            ));
                        }
                        if my_scope.own_types.contains_key(&bind_name) {
                            return Err(CompileError::new(
                                imp.span,
                                format!("imported type '{bind_name}' conflicts with local type declaration"),
                            ));
                        }
                        let msg =
                            format!("ambiguous type '{bind_name}'; use qualified path or alias");
                        insert_binding(
                            &mut my_scope.visible_types,
                            bind_name.clone(),
                            ty,
                            msg.clone(),
                        );
                        if imp.is_pub {
                            insert_binding(&mut my_scope.export_types, bind_name, ty, msg);
                        }
                    }
                }
                ResolvedUseKind::Group(items) => {
                    for it in items {
                        if let Some(binding) = target_scope.export_types.get(&it.name) {
                            let ty = binding.resolve(it.span)?;
                            let bind_name = it.alias.as_deref().unwrap_or(&it.name).to_string();
                            if is_reserved_type_name(&bind_name) {
                                return Err(CompileError::new(
                                    it.span,
                                    format!(
                                        "imported alias '{bind_name}' conflicts with built-in type"
                                    ),
                                ));
                            }
                            if my_scope.own_types.contains_key(&bind_name) {
                                return Err(CompileError::new(
                                    it.span,
                                    format!("imported type '{bind_name}' conflicts with local type declaration"),
                                ));
                            }
                            let msg = format!(
                                "ambiguous type '{bind_name}'; use qualified path or alias"
                            );
                            insert_binding(
                                &mut my_scope.visible_types,
                                bind_name.clone(),
                                ty,
                                msg.clone(),
                            );
                            if imp.is_pub {
                                insert_binding(&mut my_scope.export_types, bind_name, ty, msg);
                            }
                        }
                    }
                }
                ResolvedUseKind::Glob => {
                    for (tname, binding) in &target_scope.export_types {
                        if let Binding::Unique(ty) = binding {
                            if !my_scope.own_types.contains_key(tname) {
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
                }
            }
        }
        scopes[mid.0] = my_scope;
    }

    // Pass 0b: Resolve field types inside structs & enums using each defining module's scope.
    for &(sid, mid, decl) in &struct_decls {
        let mut seen_fields = HashSet::new();
        let mut fdefs = Vec::with_capacity(decl.fields.len());
        for f in &decl.fields {
            if !seen_fields.insert(f.name.as_str()) {
                return Err(CompileError::new(
                    f.span,
                    format!("duplicate field '{}' in struct '{}'", f.name, decl.name),
                ));
            }
            let fty = resolve_type(&f.ty, mid, &scopes, &mut checker.types, false)?;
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
    }

    for &(eid, mid, decl) in &enum_decls {
        for (vidx, vdecl) in decl.variants.iter().enumerate() {
            let mut seen_vf = HashSet::new();
            let mut vfdefs = Vec::with_capacity(vdecl.fields.len());
            for f in &vdecl.fields {
                if !seen_vf.insert(f.name.as_str()) {
                    return Err(CompileError::new(
                        f.span,
                        format!(
                            "duplicate field '{}' in variant '{}.{}'",
                            f.name, decl.name, vdecl.name
                        ),
                    ));
                }
                let fty = resolve_type(&f.ty, mid, &scopes, &mut checker.types, false)?;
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
    }

    // Pass 0c: DFS value-containment cycle check & exact Trit layout computation.
    compute_composite_layouts(&mut checker.types, &struct_decls, &enum_decls)?;

    // Pass 1 (in topological order):
    // Import functions/extensions/globals from dependency modules, register inherent methods,
    // extension methods, free functions, and check & register globals in dependency order.
    let mut pending_top_funcs: Vec<PendingTopFunc<'_>> = Vec::new();
    let mut pending_methods: Vec<PendingMethod<'_>> = Vec::new();

    for &mid in &graph.topo_order {
        let lmod = &graph.modules[mid.0];

        // 1a. Embedded methods inside structs declared in `mid`.
        for &(sid, smid, st_decl) in &struct_decls {
            if smid != mid {
                continue;
            }
            let self_ty = Type::Struct(sid);
            for m in &st_decl.methods {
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
                {
                    return Err(CompileError::new(
                        m.span,
                        format!("duplicate method '{}' on struct '{}'", m.name, st_decl.name),
                    ));
                }
                let sig =
                    checker.register_method_sig(mid, &scopes, self_ty, &st_decl.name, m, "__m")?;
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

        // 1b. Module top-level functions & extension methods.
        for item in &lmod.program.items {
            if let TopItem::Func(decl) = item {
                if let Some(recv_path) = &decl.receiver {
                    let recv_ty = resolve_type_path(recv_path, mid, &scopes, true, decl.span)?;
                    if recv_ty == Type::Unit {
                        return Err(CompileError::new(
                            decl.span,
                            "cannot define extension method on `unit`",
                        ));
                    }
                    if decl.name == "drop" {
                        return Err(CompileError::new(
                            decl.span,
                            "`drop` destructors must be declared directly inside `struct` definitions",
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
                                    recv_path.join(".")
                                ),
                            ));
                        }
                        if checker.methods.contains_key(&(recv_ty, decl.name.clone()))
                            || checker
                                .static_methods
                                .contains_key(&(recv_ty, decl.name.clone()))
                        {
                            return Err(CompileError::new(
                                decl.span,
                                format!(
                                    "extension method '{}.{}' conflicts with inherent method on `{}`",
                                    recv_path.join("."),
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
                                recv_path.join("."),
                                decl.name
                            ),
                        ));
                    }
                    let recv_disp = recv_path.join("_");
                    let sig = checker
                        .register_method_sig(mid, &scopes, recv_ty, &recv_disp, decl, "__ext")?;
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
                        || scopes[mid.0].own_funcs.contains_key(&decl.name)
                        || scopes[mid.0].own_globals.contains_key(&decl.name)
                    {
                        return Err(CompileError::new(
                            decl.span,
                            format!("duplicate top-level symbol '{}'", decl.name),
                        ));
                    }
                    let mut params = Vec::with_capacity(decl.params.len());
                    for p in &decl.params {
                        if p.name == "self" {
                            return Err(CompileError::new(
                                p.span,
                                "`self` parameter is only allowed in struct or extension methods",
                            ));
                        }
                        let ty = resolve_type(&p.ty, mid, &scopes, &mut checker.types, true)?;
                        params.push((p.mode, p.name.clone(), ty));
                    }
                    let ret_ty =
                        resolve_type(&decl.return_type, mid, &scopes, &mut checker.types, true)?;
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
                }
            }
        }

        // 1c. Populate imported functions, globals, and extension methods from dependency exports.
        let mut my_scope = scopes[mid.0].clone();
        for imp in &lmod.imports {
            let target_scope = &scopes[imp.target_mod.0];
            match &imp.kind {
                ResolvedUseKind::Module { .. } => {
                    // Explicit module import enables `pub` extension methods defined in target module.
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
                    for (gname, binding) in &target_scope.export_globals {
                        if let Binding::Unique(entry) = binding {
                            if !my_scope.own_funcs.contains_key(gname)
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
                }
            }
        }
        scopes[mid.0] = my_scope;

        // 1d. Register module globals in source order (dependencies already registered & initialized before `mid`).
        for item in &lmod.program.items {
            if let TopItem::Binding(bind) = item {
                if scopes[mid.0].own_types.contains_key(&bind.name)
                    || scopes[mid.0].own_funcs.contains_key(&bind.name)
                    || scopes[mid.0].own_globals.contains_key(&bind.name)
                {
                    return Err(CompileError::new(
                        bind.span,
                        format!("duplicate top-level symbol '{}'", bind.name),
                    ));
                }
                let ty = match &bind.ty {
                    Some(tr) => resolve_type(tr, mid, &scopes, &mut checker.types, true)?,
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
                    checker.check_global_init(&scopes[mid.0], &scopes, init_expr, ty)?;
                let id = VarId(checker.globals.len());
                let entry = VarEntry {
                    id,
                    ty,
                    is_var: bind.mutability == Mutability::Var,
                    is_global: true,
                    is_move_param: false,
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
    }

    // Verify `main` entrypoint ONLY in `graph.entry_id`.
    let entry_scope = &scopes[graph.entry_id.0];
    let main_sig = entry_scope
        .own_funcs
        .get("main")
        .map(|(s, _)| s.clone())
        .ok_or_else(|| {
            CompileError::new(Span::default(), "missing entrypoint `func main() -> i27`")
        })?;
    if !main_sig.params.is_empty()
        || (main_sig.return_type != Type::I27
            && !matches!(main_sig.return_type, Type::Enum(id) if checker.types.result_types(id) == Some((Type::I27,Type::Struct(checker.types.error_struct)))))
    {
        return Err(CompileError::new(
            Span::default(),
            "entrypoint must have signature `func main() -> i27` or `func main() -> Result<i27, Error>`",
        ));
    }

    // Pass 2: Check all functions and methods across all modules.
    for pf in pending_top_funcs {
        checker.check_func_body(&scopes[pf.mod_id.0], &scopes, pf.id, &pf.sig, pf.decl, &[])?;
    }
    for pm in pending_methods {
        checker.check_func_body(&scopes[pm.mod_id.0], &scopes, pm.id, &pm.sig, pm.decl, &[])?;
    }

    let funcs: Vec<TypedFunc> = checker
        .funcs
        .into_iter()
        .map(|opt| opt.expect("every declared function checked"))
        .collect();

    verify_global_borrow_exclusivity(&funcs, &checker.globals)?;

    Ok(TypedProgram {
        types: checker.types,
        globals: checker.globals,
        funcs,
        main_id: main_sig.id,
    })
}

fn import_single_value_or_ext(
    my_scope: &mut ModScope,
    target_scope: &ModScope,
    name: &str,
    alias: Option<&str>,
    is_pub: bool,
    span: Span,
    types: &TypeRegistry,
) -> Result<(), CompileError> {
    let bind_name = alias.unwrap_or(name).to_string();
    let mut matched = target_scope.export_types.contains_key(name);

    if let Some(binding) = target_scope.export_funcs.get(name) {
        matched = true;
        let sig = binding.resolve(span)?;
        if my_scope.own_funcs.contains_key(&bind_name)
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

    if let Some(binding) = target_scope.export_globals.get(name) {
        matched = true;
        let entry = binding.resolve(span)?;
        if my_scope.own_funcs.contains_key(&bind_name)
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
    }

    if !matched {
        let priv_note = if target_scope.own_types.contains_key(name)
            || target_scope.own_funcs.contains_key(name)
            || target_scope.own_globals.contains_key(name)
            || target_scope.own_ext_methods.keys().any(|(_, m)| m == name)
        {
            format!("item '{name}' is private in target module (requires `pub`)")
        } else {
            format!("unknown item '{name}' in imported module")
        };
        return Err(CompileError::new(span, priv_note));
    }
    Ok(())
}

fn is_reserved_type_name(name: &str) -> bool {
    Type::from_name(name).is_some()
        || matches!(
            name,
            "Error" | "Result" | "_" | "vec" | "list" | "string" | "ptr" | "self"
        )
}

fn resolve_module_path(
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

fn resolve_type_path(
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
            if all_scopes[target_mid.0].own_types.contains_key(tname) {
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

fn resolve_type(
    tr: &TypeRef,
    cur_mod: ModuleId,
    all_scopes: &[ModScope],
    types: &mut TypeRegistry,
    finalize_widths: bool,
) -> Result<Type, CompileError> {
    if tr.single_name() == Some("ptr") {
        if tr.generics.len() != 1 {
            return Err(CompileError::new(
                tr.span,
                "`ptr<T>` expects exactly 1 type argument `T`",
            ));
        }
        let elem_ty = match &tr.generics[0] {
            TypeArg::Type(inner) => {
                resolve_type(inner, cur_mod, all_scopes, types, finalize_widths)?
            }
            TypeArg::ConstInt(_, sp) => {
                return Err(CompileError::new(*sp, "`ptr<T>` argument must be a type"));
            }
        };
        let pid = types.intern_ptr(elem_ty, tr.is_var_ptr, tr.nullable);
        return Ok(Type::Ptr(pid));
    }
    if tr.is_var_ptr {
        return Err(CompileError::new(
            tr.span,
            "`var` modifier in type position is only valid on `ptr<T>`",
        ));
    }
    if tr.nullable {
        return Err(CompileError::new(
            tr.span,
            "suffix `?` is only supported on `ptr<T>` pointer types in P3-A4a",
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
                types,
                finalize_widths,
            )?);
        }
        return Ok(if name == "Result" {
            if finalize_widths && args.iter().any(|&ty| types.width_trits(ty) == u32::MAX) {
                return Err(CompileError::new(
                    tr.span,
                    "Result width exceeds u32 capacity",
                ));
            }
            Type::Enum(types.intern_result(args[0], args[1]))
        } else if finalize_widths {
            Type::List(
                types
                    .intern_list_checked(args[0])
                    .map_err(|msg| CompileError::new(tr.span, msg))?,
            )
        } else {
            Type::List(types.intern_list(args[0]))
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
            TypeArg::Type(inner) => {
                resolve_type(inner, cur_mod, all_scopes, types, finalize_widths)?
            }
            TypeArg::ConstInt(_, sp) => {
                return Err(CompileError::new(
                    *sp,
                    "first argument of `vec<T, N>` must be a type",
                ));
            }
        };
        let len = match &tr.generics[1] {
            TypeArg::ConstInt(n, _) => *n,
            TypeArg::Type(t) => {
                return Err(CompileError::new(
                    t.span,
                    "second argument of `vec<T, N>` must be a non-negative integer length",
                ));
            }
        };
        let vid = if finalize_widths {
            types
                .intern_vec_checked(elem_ty, len)
                .map_err(|m| CompileError::new(tr.span, m))?
        } else {
            types.intern_vec(elem_ty, len)
        };
        return Ok(Type::Vec(vid));
    }
    if !tr.generics.is_empty() {
        return Err(CompileError::new(
            tr.span,
            "user generic types are deferred to P3-B",
        ));
    }
    resolve_type_path(&tr.path, cur_mod, all_scopes, true, tr.span)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum VisitState {
    Visiting,
    Done,
}

fn compute_composite_layouts(
    types: &mut TypeRegistry,
    struct_decls: &[(StructId, ModuleId, &StructDecl)],
    enum_decls: &[(EnumId, ModuleId, &EnumDecl)],
) -> Result<(), CompileError> {
    let mut state: HashMap<(bool, usize), VisitState> = HashMap::new();

    fn visit_type(
        ty: Type,
        span: Span,
        types: &mut TypeRegistry,
        struct_decls: &HashMap<StructId, &StructDecl>,
        enum_decls: &HashMap<EnumId, &EnumDecl>,
        state: &mut HashMap<(bool, usize), VisitState>,
    ) -> Result<u32, CompileError> {
        match ty {
            Type::Struct(cs) => visit((false, cs.0), span, types, struct_decls, enum_decls, state),
            Type::Enum(ce) => visit((true, ce.0), span, types, struct_decls, enum_decls, state),
            Type::Ptr(_) => Ok(27), // Fixed 27T address breaks recursive value containment!
            Type::Vec(vid) => {
                let elem = types.vecs[vid.0].elem;
                let len = types.vecs[vid.0].len;
                if i64::from(len) > btvm::core::H {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "vector length {len} exceeds BTVM H bound ({})",
                            btvm::core::H
                        ),
                    ));
                }
                let elem_w = visit_type(elem, span, types, struct_decls, enum_decls, state)?;
                if len > 0 && elem_w == 0 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "non-empty `vec<{}, {len}>` cannot have zero-width element type",
                            types.type_name(elem)
                        ),
                    ));
                }
                let total = elem_w.checked_mul(len).ok_or_else(|| {
                    CompileError::new(span, "vector layout width exceeds u32 capacity")
                })?;
                types.vecs[vid.0].elem_width_trits = elem_w;
                types.vecs[vid.0].width_trits = total;
                Ok(total)
            }
            scalar => Ok(scalar.width_trits()),
        }
    }

    fn visit(
        key: (bool, usize), // (is_enum, idx)
        span: Span,
        types: &mut TypeRegistry,
        struct_decls: &HashMap<StructId, &StructDecl>,
        enum_decls: &HashMap<EnumId, &EnumDecl>,
        state: &mut HashMap<(bool, usize), VisitState>,
    ) -> Result<u32, CompileError> {
        match state.get(&key) {
            Some(VisitState::Done) => {
                let ty = if key.0 {
                    Type::Enum(EnumId(key.1))
                } else {
                    Type::Struct(StructId(key.1))
                };
                return Ok(types.width_trits(ty));
            }
            Some(VisitState::Visiting) => {
                return Err(CompileError::new(
                    span,
                    "recursive composite type has infinite size",
                ));
            }
            None => {}
        }
        state.insert(key, VisitState::Visiting);

        if !key.0 {
            let sid = key.1;
            let num_fields = types.structs[sid].fields.len();
            let mut offset = 0u32;
            for fidx in 0..num_fields {
                let fty = types.structs[sid].fields[fidx].ty;
                let fspan = struct_decls
                    .get(&StructId(sid))
                    .map_or(span, |d| d.fields[fidx].span);
                let fw = visit_type(fty, fspan, types, struct_decls, enum_decls, state)?;
                let fdef = &mut types.structs[sid].fields[fidx];
                fdef.offset_trits = offset;
                fdef.width_trits = fw;
                offset = offset.checked_add(fw).ok_or_else(|| {
                    CompileError::new(fspan, "struct layout width exceeds u32 capacity")
                })?;
            }
            types.structs[sid].width_trits = offset;
            state.insert(key, VisitState::Done);
            Ok(offset)
        } else {
            let eid = key.1;
            let payload_base = types.enums[eid].payload_offset_trits;
            let num_vars = types.enums[eid].variants.len();
            let mut max_payload = 0u32;
            for vidx in 0..num_vars {
                let num_fields = types.enums[eid].variants[vidx].fields.len();
                let mut v_off = 0u32;
                for fidx in 0..num_fields {
                    let fty = types.enums[eid].variants[vidx].fields[fidx].ty;
                    let fspan = enum_decls
                        .get(&EnumId(eid))
                        .map_or(span, |d| d.variants[vidx].fields[fidx].span);
                    let fw = visit_type(fty, fspan, types, struct_decls, enum_decls, state)?;
                    let fdef = &mut types.enums[eid].variants[vidx].fields[fidx];
                    fdef.offset_trits = payload_base + v_off;
                    fdef.width_trits = fw;
                    v_off = v_off.checked_add(fw).ok_or_else(|| {
                        CompileError::new(fspan, "enum variant layout width exceeds u32 capacity")
                    })?;
                }
                types.enums[eid].variants[vidx].payload_width_trits = v_off;
                max_payload = max_payload.max(v_off);
            }
            let total = payload_base
                .checked_add(max_payload)
                .ok_or_else(|| CompileError::new(span, "enum layout width exceeds u32 capacity"))?;
            types.enums[eid].max_payload_width_trits = max_payload;
            types.enums[eid].width_trits = total;
            state.insert(key, VisitState::Done);
            Ok(total)
        }
    }

    let struct_map = struct_decls
        .iter()
        .map(|&(id, _, decl)| (id, decl))
        .collect();
    let enum_map: HashMap<_, _> = enum_decls.iter().map(|&(id, _, decl)| (id, decl)).collect();
    for &(sid, _, decl) in struct_decls {
        visit(
            (false, sid.0),
            decl.span,
            types,
            &struct_map,
            &enum_map,
            &mut state,
        )?;
    }
    for idx in 0..types.enums.len() {
        let span = enum_map
            .get(&EnumId(idx))
            .map_or(Span::default(), |d| d.span);
        visit((true, idx), span, types, &struct_map, &enum_map, &mut state)?;
    }
    for idx in 0..types.lists.len() {
        let width = visit_type(
            types.lists[idx].elem,
            Span::default(),
            types,
            &struct_map,
            &enum_map,
            &mut state,
        )?;
        if width == 0 {
            return Err(CompileError::new(
                Span::default(),
                "list element type cannot have zero width",
            ));
        }
        types.lists[idx].elem_width_trits = width;
    }
    Ok(())
}

struct Checker {
    types: TypeRegistry,
    globals: Vec<TypedGlobal>,
    funcs: Vec<Option<TypedFunc>>,
    methods: HashMap<(Type, String), FuncSig>,
    static_methods: HashMap<(Type, String), FuncSig>,
}

impl Checker {
    fn register_method_sig(
        &mut self,
        cur_mod: ModuleId,
        all_scopes: &[ModScope],
        recv_ty: Type,
        recv_name: &str,
        decl: &FuncDecl,
        prefix: &str,
    ) -> Result<FuncSig, CompileError> {
        let mut params =
            Vec::with_capacity(decl.params.len() + usize::from(decl.self_param.is_some()));
        if let Some(sp) = decl.self_param {
            let smode = match sp {
                SelfParam::Val => ParamMode::Val,
                SelfParam::Var => ParamMode::Var,
                SelfParam::Move => ParamMode::Move,
            };
            params.push((smode, "self".to_string(), recv_ty));
        }
        for p in &decl.params {
            if p.name == "self" {
                return Err(CompileError::new(
                    p.span,
                    "method receiver `self` must be the first parameter",
                ));
            }
            let ty = resolve_type(&p.ty, cur_mod, all_scopes, &mut self.types, true)?;
            params.push((p.mode, p.name.clone(), ty));
        }
        let ret_ty = resolve_type(
            &decl.return_type,
            cur_mod,
            all_scopes,
            &mut self.types,
            true,
        )?;
        let id = FuncId(self.funcs.len());
        let symbol = format!(
            "m{}_{prefix}_{recv_name}__{}__{}",
            cur_mod.0, decl.name, id.0
        );
        let sig = FuncSig {
            id,
            owner_mod: cur_mod.0,
            is_pub: decl.is_pub,
            symbol,
            params,
            return_type: ret_ty,
        };
        self.funcs.push(None);
        Ok(sig)
    }

    fn check_global_init(
        &mut self,
        scope: &ModScope,
        all_scopes: &[ModScope],
        expr: &Expr,
        target: Type,
    ) -> Result<TypedExpr, CompileError> {
        let mut funcs_scratch = Vec::new();
        let mut fn_ctx = FnChecker {
            types: &mut self.types,
            scope,
            all_scopes,
            all_funcs: &mut funcs_scratch,
            methods: &self.methods,
            static_methods: &self.static_methods,
            globals: &self.globals,
            local_scopes: vec![HashMap::new()],
            func_scopes: vec![HashMap::new()],
            block_owned_stack: vec![Vec::new()],
            locals: Vec::new(),
            init: InitState::new(),
            return_type: Type::Unit,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: true,
            in_unsafe: false,
            active_borrows: Vec::new(),
            symbol_prefix: "__global",
        };
        let checked = fn_ctx.check_expr_ctx(expr, Some(target), true)?;
        debug_assert!(fn_ctx.locals.is_empty());
        fn_ctx.coerce_to(checked, target, expr.span)
    }

    fn check_func_body(
        &mut self,
        scope: &ModScope,
        all_scopes: &[ModScope],
        id: FuncId,
        sig: &FuncSig,
        decl: &FuncDecl,
        outer_funcs: &[HashMap<String, FuncSig>],
    ) -> Result<(), CompileError> {
        let mut func_scopes = outer_funcs.to_vec();
        func_scopes.push(HashMap::new());
        let mut fn_ctx = FnChecker {
            types: &mut self.types,
            scope,
            all_scopes,
            all_funcs: &mut self.funcs,
            methods: &self.methods,
            static_methods: &self.static_methods,
            globals: &self.globals,
            local_scopes: vec![HashMap::new()],
            func_scopes,
            block_owned_stack: Vec::new(),
            locals: Vec::new(),
            init: InitState::new(),
            return_type: sig.return_type,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: false,
            in_unsafe: false,
            active_borrows: Vec::new(),
            symbol_prefix: &sig.symbol,
        };

        let mut param_ids = Vec::with_capacity(sig.params.len());
        for (pmode, pname, pty) in &sig.params {
            if *pty == Type::Unit {
                return Err(CompileError::new(
                    decl.span,
                    "parameters cannot have type `unit`",
                ));
            }
            if fn_ctx.local_scopes[0].contains_key(pname) {
                return Err(CompileError::new(
                    decl.span,
                    format!("duplicate parameter '{pname}'"),
                ));
            }
            let pid = VarId(fn_ctx.locals.len());
            let is_var = *pmode == ParamMode::Var;
            let is_move_param = *pmode == ParamMode::Move;
            fn_ctx.locals.push(TypedVar {
                id: pid,
                name: pname.clone(),
                ty: *pty,
                is_var,
                is_param: true,
                is_move_param,
                is_borrowed_ptr: false,
            });
            fn_ctx.local_scopes[0].insert(
                pname.clone(),
                VarEntry {
                    id: pid,
                    ty: *pty,
                    is_var,
                    is_global: false,
                    is_move_param,
                },
            );
            fn_ctx.init.mark_init(pid);
            param_ids.push(pid);
        }

        let typed_body = fn_ctx.check_block(&decl.body)?;
        let always_returns = !fn_ctx.reachable;
        if sig.return_type != Type::Unit && !always_returns {
            return Err(CompileError::new(
                decl.span,
                format!(
                    "function '{}' must explicitly `return` on all control-flow paths",
                    decl.name
                ),
            ));
        }

        let locals = std::mem::take(&mut fn_ctx.locals);
        self.funcs[id.0] = Some(TypedFunc {
            id,
            symbol: sig.symbol.clone(),
            params: param_ids,
            return_type: sig.return_type,
            locals,
            body: typed_body,
            span: decl.span,
        });
        Ok(())
    }
}

struct FnChecker<'a> {
    types: &'a mut TypeRegistry,
    scope: &'a ModScope,
    all_scopes: &'a [ModScope],
    all_funcs: &'a mut Vec<Option<TypedFunc>>,
    methods: &'a HashMap<(Type, String), FuncSig>,
    static_methods: &'a HashMap<(Type, String), FuncSig>,
    globals: &'a [TypedGlobal],
    local_scopes: Vec<HashMap<String, VarEntry>>,
    func_scopes: Vec<HashMap<String, FuncSig>>,
    block_owned_stack: Vec<Vec<VarId>>,
    locals: Vec<TypedVar>,
    init: InitState,
    return_type: Type,
    loop_stack: Vec<LoopFlow>,
    reachable: bool,
    in_global_init: bool,
    in_unsafe: bool,
    active_borrows: Vec<ActiveBorrow>,
    symbol_prefix: &'a str,
}

impl<'a> FnChecker<'a> {
    fn check_shared_borrow(&self, path: &PlacePath, span: Span) -> Result<(), CompileError> {
        for b in &self.active_borrows {
            if b.exclusive && paths_overlap(&b.path, path) {
                return Err(CompileError::new(
                    span,
                    format!(
                        "cannot read place while it is exclusively borrowed by {}",
                        b.reason
                    ),
                ));
            }
        }
        Ok(())
    }

    fn check_exclusive_borrow(
        &self,
        path: &PlacePath,
        span: Span,
        action: &str,
    ) -> Result<(), CompileError> {
        for b in &self.active_borrows {
            if paths_overlap(&b.path, path) {
                return Err(CompileError::new(
                    span,
                    format!("cannot {action} place while it is borrowed by {}", b.reason),
                ));
            }
        }
        Ok(())
    }

    fn with_borrow_guard<T>(
        &mut self,
        path: Option<PlacePath>,
        exclusive: bool,
        reason: &'static str,
        span: Span,
        f: impl FnOnce(&mut Self) -> Result<T, CompileError>,
    ) -> Result<T, CompileError> {
        let pushed = if let Some(p) = path {
            if exclusive {
                self.check_exclusive_borrow(&p, span, "mutably borrow")?;
            } else {
                self.check_shared_borrow(&p, span)?;
            }
            self.active_borrows.push(ActiveBorrow {
                path: p,
                exclusive,
                reason,
            });
            true
        } else {
            false
        };
        let res = f(self);
        if pushed {
            self.active_borrows.pop();
        }
        res
    }

    fn check_expr(&mut self, expr: &Expr, hint: Option<Type>) -> Result<TypedExpr, CompileError> {
        self.check_expr_ctx_inner(expr, hint, false, true)
    }

    fn check_expr_base(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
    ) -> Result<TypedExpr, CompileError> {
        self.check_expr_ctx_inner(expr, hint, false, false)
    }

    fn check_expr_consume(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
    ) -> Result<TypedExpr, CompileError> {
        self.check_expr_ctx_inner(expr, hint, true, true)
    }

    fn check_expr_ctx(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
        consume: bool,
    ) -> Result<TypedExpr, CompileError> {
        self.check_expr_ctx_inner(expr, hint, consume, true)
    }

    fn lookup_local_only(&self, name: &str) -> Option<&VarEntry> {
        for scope in self.local_scopes.iter().rev() {
            if let Some(entry) = scope.get(name) {
                return Some(entry);
            }
        }
        None
    }

    fn lookup_global(&self, name: &str, span: Span) -> Result<Option<VarEntry>, CompileError> {
        match self.scope.visible_globals.get(name) {
            Some(b) => Ok(Some(b.resolve(span)?)),
            None => Ok(None),
        }
    }

    fn lookup_func(&self, name: &str, span: Span) -> Result<Option<FuncSig>, CompileError> {
        for scope in self.func_scopes.iter().rev() {
            if let Some(sig) = scope.get(name) {
                return Ok(Some(sig.clone()));
            }
        }
        match self.scope.visible_funcs.get(name) {
            Some(b) => Ok(Some(b.resolve(span)?)),
            None => Ok(None),
        }
    }

    fn has_value(&self, name: &str) -> bool {
        self.lookup_local_only(name).is_some()
            || self.scope.visible_globals.contains_key(name)
            || self.func_scopes.iter().any(|s| s.contains_key(name))
            || self.scope.visible_funcs.contains_key(name)
    }

    fn name_in_current_scope(&self, name: &str) -> bool {
        self.local_scopes
            .last()
            .is_some_and(|s| s.contains_key(name))
            || self
                .func_scopes
                .last()
                .is_some_and(|s| s.contains_key(name))
    }

    fn check_block(&mut self, block: &Block) -> Result<TypedBlock, CompileError> {
        self.local_scopes.push(HashMap::new());
        self.func_scopes.push(HashMap::new());
        self.block_owned_stack.push(Vec::new());
        let mut stmts = Vec::new();

        for stmt in &block.stmts {
            if let Stmt::LocalFunc(decl) = stmt {
                if self.in_global_init {
                    return Err(CompileError::new(
                        decl.span,
                        "local functions are not allowed in global initializers",
                    ));
                }
                if decl.receiver.is_some() || decl.self_param.is_some() {
                    return Err(CompileError::new(
                        decl.span,
                        "local functions cannot have receivers or `self` parameter",
                    ));
                }
                if self.name_in_current_scope(&decl.name) {
                    return Err(CompileError::new(
                        decl.span,
                        format!("duplicate local symbol '{}'", decl.name),
                    ));
                }
                let mut params = Vec::new();
                for p in &decl.params {
                    if p.name == "self" {
                        return Err(CompileError::new(
                            p.span,
                            "local functions cannot have `self` parameter",
                        ));
                    }
                    params.push((
                        p.mode,
                        p.name.clone(),
                        resolve_type(
                            &p.ty,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.types,
                            true,
                        )?,
                    ));
                }
                let ret_ty = resolve_type(
                    &decl.return_type,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.types,
                    true,
                )?;
                let fid = FuncId(self.all_funcs.len());
                self.all_funcs.push(None);
                let symbol = format!("{}__{}__{}", self.symbol_prefix, decl.name, fid.0);
                let sig = FuncSig {
                    id: fid,
                    owner_mod: self.scope.mod_id,
                    is_pub: false,
                    symbol,
                    params,
                    return_type: ret_ty,
                };
                self.func_scopes
                    .last_mut()
                    .unwrap()
                    .insert(decl.name.clone(), sig);
            }
        }

        for stmt in &block.stmts {
            if let Stmt::LocalFunc(decl) = stmt {
                let sig = self
                    .func_scopes
                    .last()
                    .unwrap()
                    .get(&decl.name)
                    .unwrap()
                    .clone();
                let mut nested = FnChecker {
                    types: self.types,
                    scope: self.scope,
                    all_scopes: self.all_scopes,
                    all_funcs: self.all_funcs,
                    methods: self.methods,
                    static_methods: self.static_methods,
                    globals: self.globals,
                    local_scopes: vec![HashMap::new()],
                    func_scopes: self.func_scopes.clone(),
                    block_owned_stack: Vec::new(),
                    locals: Vec::new(),
                    init: InitState::new(),
                    return_type: sig.return_type,
                    loop_stack: Vec::new(),
                    reachable: true,
                    in_global_init: false,
                    in_unsafe: false,
                    active_borrows: Vec::new(),
                    symbol_prefix: &sig.symbol.clone(),
                };
                let mut param_ids = Vec::new();
                for (pmode, pname, pty) in &sig.params {
                    if *pty == Type::Unit {
                        return Err(CompileError::new(
                            decl.span,
                            "parameters cannot have type `unit`",
                        ));
                    }
                    if nested.local_scopes[0].contains_key(pname) {
                        return Err(CompileError::new(
                            decl.span,
                            format!("duplicate parameter '{pname}'"),
                        ));
                    }
                    let pid = VarId(nested.locals.len());
                    let is_var = *pmode == ParamMode::Var;
                    let is_move_param = *pmode == ParamMode::Move;
                    nested.locals.push(TypedVar {
                        id: pid,
                        name: pname.clone(),
                        ty: *pty,
                        is_var,
                        is_param: true,
                        is_move_param,
                        is_borrowed_ptr: false,
                    });
                    nested.local_scopes[0].insert(
                        pname.clone(),
                        VarEntry {
                            id: pid,
                            ty: *pty,
                            is_var,
                            is_global: false,
                            is_move_param,
                        },
                    );
                    nested.init.mark_init(pid);
                    param_ids.push(pid);
                }
                let body = nested.check_block(&decl.body)?;
                let always_ret = !nested.reachable;
                if sig.return_type != Type::Unit && !always_ret {
                    return Err(CompileError::new(
                        decl.span,
                        format!(
                            "local function '{}' must explicitly `return` on all paths",
                            decl.name
                        ),
                    ));
                }
                self.all_funcs[sig.id.0] = Some(TypedFunc {
                    id: sig.id,
                    symbol: sig.symbol,
                    params: param_ids,
                    return_type: sig.return_type,
                    locals: nested.locals,
                    body,
                    span: decl.span,
                });
            }
        }

        for stmt in &block.stmts {
            if matches!(stmt, Stmt::LocalFunc(_)) {
                continue;
            }
            let checked = match self.check_stmt(stmt) {
                Ok(c) => c,
                Err(e) => {
                    self.block_owned_stack.pop();
                    self.func_scopes.pop();
                    self.local_scopes.pop();
                    return Err(e);
                }
            };
            stmts.extend(checked);
        }

        let owned_locals = self.block_owned_stack.pop().unwrap_or_default();
        self.func_scopes.pop();
        self.local_scopes.pop();
        Ok(TypedBlock {
            owned_locals,
            stmts,
        })
    }

    fn resolve_assign_place(
        &mut self,
        target: &AssignTarget,
    ) -> Result<(TypedPlace, Option<PlacePath>, bool, String), CompileError> {
        let mut path_steps = Vec::new();
        let mut place_steps = Vec::new();
        let (place_root, var_root_pair, root_is_var, mut cur_ty, label_name) = match &target.root {
            AssignRoot::Ident(base) => {
                if let Some(entry) = self.lookup_local_only(base) {
                    (
                        TypedPlaceRoot::Var {
                            id: entry.id,
                            is_global: false,
                        },
                        Some((entry.id, false)),
                        entry.is_var,
                        entry.ty,
                        base.clone(),
                    )
                } else if let Some(entry) = self.lookup_global(base, target.span)? {
                    (
                        TypedPlaceRoot::Var {
                            id: entry.id,
                            is_global: true,
                        },
                        Some((entry.id, true)),
                        entry.is_var,
                        entry.ty,
                        base.clone(),
                    )
                } else {
                    return Err(CompileError::new(
                        target.span,
                        format!("unknown variable '{base}'"),
                    ));
                }
            }
            AssignRoot::Deref(ptr_expr) => {
                if !self.in_unsafe {
                    return Err(CompileError::new(
                        target.span,
                        "pointer dereference write requires an `unsafe { ... }` block",
                    ));
                }
                let ptr_typed = self.check_expr(ptr_expr, None)?;
                let Type::Ptr(pid) = ptr_typed.ty else {
                    return Err(CompileError::new(
                        ptr_expr.span,
                        format!(
                            "cannot dereference non-pointer type `{}`",
                            self.types.type_name(ptr_typed.ty)
                        ),
                    ));
                };
                let pdef = self.types.ptr_def(pid).clone();
                if pdef.nullable {
                    return Err(CompileError::new(
                        ptr_expr.span,
                        "cannot dereference nullable pointer `ptr<T>?` directly",
                    ));
                }
                if !pdef.is_var {
                    return Err(CompileError::new(
                        target.span,
                        "cannot write through read-only `ptr<T>` (requires `var ptr<T>`)",
                    ));
                }
                if pdef.elem == Type::Unit {
                    return Err(CompileError::new(
                        ptr_expr.span,
                        "cannot dereference `ptr<unit>`",
                    ));
                }
                (
                    TypedPlaceRoot::Deref(Box::new(ptr_typed)),
                    None,
                    true,
                    pdef.elem,
                    "*ptr".to_string(),
                )
            }
        };

        let mut all_fields_var = true;
        for step in &target.steps {
            match step {
                AssignStep::Field(fname, fspan) => {
                    let Type::Struct(sid) = cur_ty else {
                        return Err(CompileError::new(
                            *fspan,
                            format!(
                                "cannot access field '{fname}' on non-struct type `{}`",
                                self.types.type_name(cur_ty)
                            ),
                        ));
                    };
                    let sdef = &self.types.structs[sid.0];
                    let Some((fidx, fdef)) = sdef
                        .fields
                        .iter()
                        .enumerate()
                        .find(|(_, f)| &f.name == fname)
                    else {
                        return Err(CompileError::new(
                            *fspan,
                            format!("struct `{}` has no field '{fname}'", sdef.name),
                        ));
                    };
                    if sdef.owner_mod != self.scope.mod_id && !fdef.is_pub {
                        return Err(CompileError::new(
                            *fspan,
                            format!("field '{fname}' of struct `{}` is private", sdef.name),
                        ));
                    }
                    path_steps.push(PathStep::Field(fidx));
                    place_steps.push(TypedPlaceStep::StaticOffset(fdef.offset_trits));
                    cur_ty = fdef.ty;
                    all_fields_var &= fdef.is_var;
                }
                AssignStep::Index(idx_expr, ispan) => {
                    let guard_path =
                        if matches!(cur_ty, Type::List(_)) || self.types.is_move(cur_ty) {
                            var_root_pair.map(|root| PlacePath {
                                root,
                                steps: path_steps.clone(),
                            })
                        } else {
                            None
                        };
                    let idx_checked = self.with_borrow_guard(
                        guard_path,
                        false,
                        "index target",
                        *ispan,
                        |this| this.check_expr(idx_expr, Some(Type::I27)),
                    )?;
                    if !idx_checked.ty.is_int() {
                        return Err(CompileError::new(
                            idx_expr.span,
                            format!(
                                "index must be a balanced integer, found `{}`",
                                self.types.type_name(idx_checked.ty)
                            ),
                        ));
                    }
                    let idx_i27 = self.coerce_to(idx_checked, Type::I27, idx_expr.span)?;
                    match cur_ty {
                        Type::Vec(vid) => {
                            let vdef = self.types.vecs[vid.0].clone();
                            if let Some(k) = extract_const_vec_index(&idx_i27, vdef.len) {
                                path_steps.push(PathStep::ConstIndex(k));
                                place_steps
                                    .push(TypedPlaceStep::StaticOffset(k * vdef.elem_width_trits));
                            } else {
                                path_steps.push(PathStep::DynIndex);
                                place_steps.push(TypedPlaceStep::DynamicIndex {
                                    index: Box::new(idx_i27),
                                    len: vdef.len,
                                    elem_width_trits: vdef.elem_width_trits,
                                });
                            }
                            cur_ty = vdef.elem;
                        }
                        Type::List(lid) => {
                            let ldef = self.types.lists[lid.0].clone();
                            path_steps.push(PathStep::DynIndex);
                            place_steps.push(TypedPlaceStep::ListDynamicIndex {
                                index: Box::new(idx_i27),
                                elem_width_trits: ldef.elem_width_trits,
                            });
                            cur_ty = ldef.elem;
                        }
                        _ => {
                            return Err(CompileError::new(
                                *ispan,
                                format!(
                                    "cannot index into non-vector/non-list type `{}`",
                                    self.types.type_name(cur_ty)
                                ),
                            ));
                        }
                    }
                }
            }
        }

        let typed_place = TypedPlace {
            root: place_root,
            steps: place_steps,
            ty: cur_ty,
        };
        let path_opt = var_root_pair.map(|root| PlacePath {
            root,
            steps: path_steps,
        });
        Ok((
            typed_place,
            path_opt,
            root_is_var && all_fields_var,
            label_name,
        ))
    }

    fn check_stmt(&mut self, stmt: &Stmt) -> Result<Vec<TypedStmt>, CompileError> {
        if self.in_global_init {
            return Err(CompileError::new(
                stmt_span(stmt),
                "statements are not allowed inside global initializers",
            ));
        }
        match stmt {
            Stmt::LocalFunc(_) => Ok(Vec::new()),
            Stmt::Unsafe { body, .. } => {
                let prev = self.in_unsafe;
                self.in_unsafe = true;
                let res = self.check_block(body);
                self.in_unsafe = prev;
                Ok(vec![TypedStmt::Unsafe(res?)])
            }
            Stmt::Asm(asm_block) => {
                if !self.in_unsafe {
                    return Err(CompileError::new(
                        asm_block.span,
                        "`asm` blocks are only allowed inside `unsafe { ... }`",
                    ));
                }
                let parts = self.check_asm_block(asm_block)?;
                Ok(vec![TypedStmt::Asm { parts }])
            }
            Stmt::Binding(bind) => {
                if self.name_in_current_scope(&bind.name) {
                    return Err(CompileError::new(
                        bind.span,
                        format!("duplicate declaration '{}'", bind.name),
                    ));
                }
                let explicit_ty = match &bind.ty {
                    Some(tr) => Some(resolve_type(
                        tr,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.types,
                        true,
                    )?),
                    None => None,
                };
                if explicit_ty == Some(Type::Unit) {
                    return Err(CompileError::new(
                        bind.span,
                        "variables cannot have type `unit`",
                    ));
                }
                let mut out = Vec::new();
                match (explicit_ty, &bind.init) {
                    (Some(t), Some(init)) => {
                        let e = self.check_expr_consume(init, Some(t))?;
                        let coerced = self.coerce_to(e, t, init.span)?;
                        let id = self.alloc_local(bind, t);
                        if self.reachable {
                            self.init.mark_init(id);
                        }
                        out.push(TypedStmt::Assign {
                            target: TypedPlace {
                                root: TypedPlaceRoot::Var {
                                    id,
                                    is_global: false,
                                },
                                steps: Vec::new(),
                                ty: t,
                            },
                            value: coerced,
                        });
                    }
                    (None, Some(init)) => {
                        let e = self.check_expr_consume(init, None)?;
                        if e.ty == Type::Unit {
                            return Err(CompileError::new(
                                bind.span,
                                "cannot bind `unit` expression to variable",
                            ));
                        }
                        let t = e.ty;
                        let id = self.alloc_local(bind, t);
                        if self.reachable {
                            self.init.mark_init(id);
                        }
                        out.push(TypedStmt::Assign {
                            target: TypedPlace {
                                root: TypedPlaceRoot::Var {
                                    id,
                                    is_global: false,
                                },
                                steps: Vec::new(),
                                ty: t,
                            },
                            value: e,
                        });
                    }
                    (Some(t), None) => {
                        self.alloc_local(bind, t);
                    }
                    (None, None) => {
                        return Err(CompileError::new(
                            bind.span,
                            "uninitialized variable must specify `: Type`",
                        ));
                    }
                }
                Ok(out)
            }
            Stmt::Assign {
                target,
                op,
                value,
                span,
            } => {
                let (place, path_opt, is_fully_var, label_name) =
                    self.resolve_assign_place(target)?;
                let has_projection = !place.steps.is_empty();
                let list_guard_path = if place
                    .steps
                    .iter()
                    .any(|s| matches!(s, TypedPlaceStep::ListDynamicIndex { .. }))
                {
                    path_opt.clone()
                } else {
                    None
                };

                if *op == AssignOp::Assign {
                    match &place.root {
                        TypedPlaceRoot::Deref(_) => {
                            if !is_fully_var {
                                return Err(CompileError::new(
                                    *span,
                                    "cannot mutate immutable `val` field through dereference",
                                ));
                            }
                            let e = self.check_expr_consume(value, Some(place.ty))?;
                            let coerced = self.coerce_to(e, place.ty, *span)?;
                            Ok(vec![TypedStmt::Assign {
                                target: place,
                                value: coerced,
                            }])
                        }
                        TypedPlaceRoot::Var { id, is_global } => {
                            let id = *id;
                            let is_global = *is_global;
                            if let Some(ref tp) = path_opt {
                                self.check_exclusive_borrow(tp, *span, "mutate")?;
                            }
                            if has_projection {
                                if !is_global && !self.init.must_live.contains(&id) {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "variable '{label_name}' may be uninitialized or moved before projected write"
                                        ),
                                    ));
                                }
                                if !is_fully_var {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "cannot mutate immutable `val` binding or field in '{label_name}'"
                                        ),
                                    ));
                                }
                                let e = self.with_borrow_guard(
                                    list_guard_path,
                                    false,
                                    "list element assignment target",
                                    *span,
                                    |this| this.check_expr_consume(value, Some(place.ty)),
                                )?;
                                let coerced = self.coerce_to(e, place.ty, *span)?;
                                if self.reachable
                                    && !is_global
                                    && !self.init.must_live.contains(&id)
                                {
                                    return Err(CompileError::new(*span, format!("variable '{label_name}' was moved while evaluating projected assignment right-hand side")));
                                }
                                Ok(vec![TypedStmt::Assign {
                                    target: place,
                                    value: coerced,
                                }])
                            } else {
                                if !is_fully_var && (is_global || self.init.may.contains(&id)) {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "cannot reassign immutable `val` variable '{label_name}'"
                                        ),
                                    ));
                                }
                                let e = self.check_expr_consume(value, Some(place.ty))?;
                                let coerced = self.coerce_to(e, place.ty, *span)?;
                                if self.reachable {
                                    if !is_fully_var && self.init.may.contains(&id) {
                                        return Err(CompileError::new(
                                            *span,
                                            format!(
                                                "cannot reassign immutable `val` variable '{label_name}'"
                                            ),
                                        ));
                                    }
                                    self.init.mark_init(id);
                                }
                                Ok(vec![TypedStmt::Assign {
                                    target: place,
                                    value: coerced,
                                }])
                            }
                        }
                    }
                } else {
                    if !is_fully_var {
                        return Err(CompileError::new(
                            *span,
                            format!("cannot compound-assign immutable `val` '{label_name}'"),
                        ));
                    }
                    if let TypedPlaceRoot::Var { id, is_global } = &place.root {
                        if let Some(ref tp) = path_opt {
                            self.check_exclusive_borrow(tp, *span, "mutate")?;
                        }
                        if !*is_global && !self.init.must_live.contains(id) {
                            return Err(CompileError::new(
                                *span,
                                format!("variable '{label_name}' may be uninitialized or moved before read"),
                            ));
                        }
                    }
                    let bin_op = match op {
                        AssignOp::AddAssign => BinaryOp::Add,
                        AssignOp::SubAssign => BinaryOp::Sub,
                        AssignOp::MulAssign => BinaryOp::Mul,
                        AssignOp::DivAssign => BinaryOp::Div,
                        AssignOp::ModAssign => BinaryOp::Mod,
                        AssignOp::Assign => unreachable!(),
                    };
                    let valid_compound = if let Type::Vec(vid) = place.ty {
                        let elem = self.types.vecs[vid.0].elem;
                        elem.is_numeric() && !(bin_op == BinaryOp::Mod && elem.is_float())
                    } else {
                        place.ty.is_numeric() && !(bin_op == BinaryOp::Mod && place.ty.is_float())
                    };
                    if !valid_compound {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "invalid compound assignment on type '{}'",
                                self.types.type_name(place.ty)
                            ),
                        ));
                    }
                    let rhs = self.with_borrow_guard(
                        list_guard_path,
                        false,
                        "list element assignment target",
                        *span,
                        |this| this.check_expr(value, Some(place.ty)),
                    )?;
                    if let TypedPlaceRoot::Var { id, is_global } = &place.root {
                        if self.reachable && !*is_global && !self.init.must_live.contains(id) {
                            return Err(CompileError::new(*span, format!("variable '{label_name}' was moved while evaluating compound assignment right-hand side")));
                        }
                    }
                    let rhs_coerced = self.coerce_to(rhs, place.ty, *span)?;
                    Ok(vec![TypedStmt::CompoundAssign {
                        target: place,
                        op: bin_op,
                        value: rhs_coerced,
                    }])
                }
            }
            Stmt::If {
                cond,
                then_block,
                else_branch,
                span,
            } => {
                let c = self.check_expr(cond, Some(Type::Bool))?;
                if c.ty != Type::Bool {
                    return Err(CompileError::new(
                        *span,
                        format!(
                            "`if` condition must be `bool`, found `{}`",
                            self.types.type_name(c.ty)
                        ),
                    ));
                }
                let after_cond_init = self.init.clone();
                let after_cond_reach = self.reachable;
                let tb = self.check_block(then_block)?;
                let then_init = self.init.clone();
                let then_reach = self.reachable;

                self.init = after_cond_init.clone();
                self.reachable = after_cond_reach;
                let (eb_opt, else_init, else_reach) = match else_branch {
                    Some(ElseBranch::Block(b)) => {
                        let eb = self.check_block(b)?;
                        (Some(eb), self.init.clone(), self.reachable)
                    }
                    Some(ElseBranch::ElseIf(elif)) => {
                        let es = self.check_stmt(elif)?;
                        (
                            Some(TypedBlock {
                                owned_locals: Vec::new(),
                                stmts: es,
                            }),
                            self.init.clone(),
                            self.reachable,
                        )
                    }
                    None => (None, after_cond_init, after_cond_reach),
                };
                match (then_reach, else_reach) {
                    (true, true) => {
                        self.init = then_init.intersect(&else_init);
                        self.reachable = true;
                    }
                    (true, false) => {
                        self.init = then_init;
                        self.reachable = true;
                    }
                    (false, true) => {
                        self.init = else_init;
                        self.reachable = true;
                    }
                    (false, false) => {
                        self.init = then_init.intersect(&else_init);
                        self.reachable = false;
                    }
                }
                Ok(vec![TypedStmt::If {
                    cond: c,
                    then_block: tb,
                    else_block: eb_opt,
                }])
            }
            Stmt::For {
                is_var,
                var_name,
                iter,
                body,
                span,
            } => {
                let iter_typed = self.check_expr(iter, None)?;
                let elem_ty = match iter_typed.ty {
                    Type::Vec(vid) => self.types.vecs[vid.0].elem,
                    Type::List(lid) => self.types.lists[lid.0].elem,
                    _ => {
                        return Err(CompileError::new(
                            iter.span,
                            format!(
                                "`for` expects a `vec<T, N>` or `list<T>`, found `{}`",
                                self.types.type_name(iter_typed.ty)
                            ),
                        ));
                    }
                };
                if *is_var {
                    self.validate_mutable_lvalue_from_typed(&iter_typed)?;
                }
                let lock_path = self.extract_path_from_typed_expr(&iter_typed);
                if let Some(ref p) = lock_path {
                    if *is_var {
                        self.check_exclusive_borrow(p, *span, "mutably iterate over")?;
                    } else {
                        self.check_shared_borrow(p, *span)?;
                    }
                }
                if self.name_in_current_scope(var_name) {
                    return Err(CompileError::new(
                        *span,
                        format!("duplicate loop variable '{var_name}'"),
                    ));
                }

                let var_id = VarId(self.locals.len());
                self.locals.push(TypedVar {
                    id: var_id,
                    name: var_name.clone(),
                    ty: elem_ty,
                    is_var: *is_var,
                    is_param: true,
                    is_move_param: false,
                    is_borrowed_ptr: true,
                });

                let mut entry_init = self.init.clone();
                let entry_reach = self.reachable;
                let saved_locals = self.locals.len();
                let saved_funcs = self.all_funcs.len();
                entry_init.retain_below(saved_locals);
                let mut header_init = entry_init.clone();
                header_init.mark_init(var_id);

                let mut typed_body = None;
                let mut final_breaks = Vec::new();
                self.with_borrow_guard(lock_path, *is_var, "for loop", *span, |this| {
                    this.local_scopes.push(HashMap::new());
                    this.local_scopes.last_mut().unwrap().insert(
                        var_name.clone(),
                        VarEntry {
                            id: var_id,
                            ty: elem_ty,
                            is_var: *is_var,
                            is_global: false,
                            is_move_param: false,
                        },
                    );

                    let res: Result<(), CompileError> = (|| loop {
                        this.locals.truncate(saved_locals);
                        this.all_funcs.truncate(saved_funcs);
                        this.init = header_init.clone();
                        this.reachable = entry_reach;

                        this.loop_stack.push(LoopFlow::default());
                        let tb = this.check_block(body)?;
                        let mut flow = this.loop_stack.pop().unwrap();

                        let mut back_edges = std::mem::take(&mut flow.continue_inits);
                        if this.reachable {
                            back_edges.push(this.init.clone());
                        }
                        for st in &mut back_edges {
                            st.retain_below(saved_locals);
                        }

                        if !back_edges.is_empty() {
                            let mut all = Vec::with_capacity(1 + back_edges.len());
                            all.push(entry_init.clone());
                            all.extend(back_edges);
                            let mut next_header = InitState::join_all(&all);
                            next_header.mark_init(var_id);
                            if next_header != header_init {
                                header_init = next_header;
                                continue;
                            }
                        }

                        typed_body = Some(tb);
                        final_breaks = flow.break_inits;
                        break Ok(());
                    })();

                    this.local_scopes.pop();
                    res
                })?;

                let mut exit_states = Vec::new();
                if entry_reach {
                    let mut s = entry_init;
                    s.retain_below(saved_locals - 1);
                    exit_states.push(s);
                }
                for mut brk in final_breaks {
                    brk.retain_below(saved_locals - 1);
                    exit_states.push(brk);
                }
                if exit_states.is_empty() {
                    self.reachable = false;
                } else {
                    self.init = InitState::join_all(&exit_states);
                    self.reachable = true;
                }
                Ok(vec![TypedStmt::For {
                    var_id,
                    is_var: *is_var,
                    iter: iter_typed,
                    body: typed_body.expect("loop body"),
                }])
            }
            Stmt::While { cond, body, span } => {
                let mut entry_init = self.init.clone();
                let entry_reach = self.reachable;
                let saved_locals = self.locals.len();
                let saved_funcs = self.all_funcs.len();
                entry_init.retain_below(saved_locals);
                let mut header_init = entry_init.clone();

                loop {
                    self.locals.truncate(saved_locals);
                    self.all_funcs.truncate(saved_funcs);
                    self.init = header_init.clone();
                    self.reachable = entry_reach;

                    let c = self.check_expr(cond, Some(Type::Bool))?;
                    if c.ty != Type::Bool {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "`while` condition must be `bool`, found `{}`",
                                self.types.type_name(c.ty)
                            ),
                        ));
                    }
                    let after_cond_init = self.init.clone();
                    let after_cond_reach = self.reachable;

                    self.loop_stack.push(LoopFlow::default());
                    let tb = self.check_block(body)?;
                    let mut flow = self.loop_stack.pop().unwrap();

                    let mut back_edges = std::mem::take(&mut flow.continue_inits);
                    if self.reachable {
                        back_edges.push(self.init.clone());
                    }
                    for st in &mut back_edges {
                        st.retain_below(saved_locals);
                    }

                    if !back_edges.is_empty() {
                        let mut all = Vec::with_capacity(1 + back_edges.len());
                        all.push(entry_init.clone());
                        all.extend(back_edges);
                        let next_header = InitState::join_all(&all);
                        if next_header != header_init {
                            header_init = next_header;
                            continue;
                        }
                    }

                    let mut exit_states = Vec::new();
                    if after_cond_reach {
                        let mut s = after_cond_init;
                        s.retain_below(saved_locals);
                        exit_states.push(s);
                    }
                    for mut brk in flow.break_inits {
                        brk.retain_below(saved_locals);
                        exit_states.push(brk);
                    }
                    if exit_states.is_empty() {
                        self.reachable = false;
                    } else {
                        self.init = InitState::join_all(&exit_states);
                        self.reachable = true;
                    }
                    return Ok(vec![TypedStmt::While { cond: c, body: tb }]);
                }
            }
            Stmt::Loop { body, .. } => {
                let mut entry_init = self.init.clone();
                let entry_reach = self.reachable;
                let saved_locals = self.locals.len();
                let saved_funcs = self.all_funcs.len();
                entry_init.retain_below(saved_locals);
                let mut header_init = entry_init.clone();

                loop {
                    self.locals.truncate(saved_locals);
                    self.all_funcs.truncate(saved_funcs);
                    self.init = header_init.clone();
                    self.reachable = entry_reach;

                    self.loop_stack.push(LoopFlow::default());
                    let tb = self.check_block(body)?;
                    let mut flow = self.loop_stack.pop().unwrap();

                    let mut back_edges = std::mem::take(&mut flow.continue_inits);
                    if self.reachable {
                        back_edges.push(self.init.clone());
                    }
                    for st in &mut back_edges {
                        st.retain_below(saved_locals);
                    }

                    if !back_edges.is_empty() {
                        let mut all = Vec::with_capacity(1 + back_edges.len());
                        all.push(entry_init.clone());
                        all.extend(back_edges);
                        let next_header = InitState::join_all(&all);
                        if next_header != header_init {
                            header_init = next_header;
                            continue;
                        }
                    }

                    if flow.break_inits.is_empty() {
                        self.reachable = false;
                    } else {
                        let mut exits = flow.break_inits;
                        for s in &mut exits {
                            s.retain_below(saved_locals);
                        }
                        self.init = InitState::join_all(&exits);
                        self.reachable = entry_reach;
                    }
                    return Ok(vec![TypedStmt::Loop { body: tb }]);
                }
            }
            Stmt::Break(span) => {
                if self.loop_stack.is_empty() {
                    return Err(CompileError::new(*span, "`break` outside of loop"));
                }
                if self.reachable {
                    let init = self.init.clone();
                    self.loop_stack.last_mut().unwrap().break_inits.push(init);
                }
                self.reachable = false;
                Ok(vec![TypedStmt::Break])
            }
            Stmt::Continue(span) => {
                if self.loop_stack.is_empty() {
                    return Err(CompileError::new(*span, "`continue` outside of loop"));
                }
                if self.reachable {
                    let init = self.init.clone();
                    self.loop_stack
                        .last_mut()
                        .unwrap()
                        .continue_inits
                        .push(init);
                }
                self.reachable = false;
                Ok(vec![TypedStmt::Continue])
            }
            Stmt::Return { value, span } => {
                let ret_val = match (self.return_type, value) {
                    (Type::Unit, None) => None,
                    (Type::Unit, Some(_)) => {
                        return Err(CompileError::new(
                            *span,
                            "`unit` function cannot return a value",
                        ));
                    }
                    (ty, Some(e)) => {
                        // §5.1: `return a` on a local owned var or `move` param implicitly moves out.
                        let checked = if let ExprKind::Ident(name) = &e.kind {
                            if let Some(entry) = self.lookup_local_only(name).cloned() {
                                if self.types.is_move(entry.ty) {
                                    if self.locals[entry.id.0].is_param && !entry.is_move_param {
                                        return Err(CompileError::new(
                                            e.span,
                                            format!(
                                                "cannot return borrowed parameter '{name}' of non-Copy type `{}`",
                                                self.types.type_name(entry.ty)
                                            ),
                                        ));
                                    }
                                    if !self.init.must.contains(&entry.id) {
                                        return Err(CompileError::new(
                                            e.span,
                                            format!(
                                                "variable '{name}' used before definite initialization"
                                            ),
                                        ));
                                    }
                                    if !self.init.must_live.contains(&entry.id) {
                                        return Err(CompileError::new(
                                            e.span,
                                            format!("use of moved variable '{name}'"),
                                        ));
                                    }
                                    if self.reachable {
                                        self.init.mark_moved(entry.id);
                                    }
                                    TypedExpr {
                                        kind: TypedExprKind::Move { id: entry.id },
                                        ty: entry.ty,
                                        span: e.span,
                                    }
                                } else {
                                    self.check_expr_consume(e, Some(ty))?
                                }
                            } else {
                                self.check_expr_consume(e, Some(ty))?
                            }
                        } else {
                            self.check_expr_consume(e, Some(ty))?
                        };
                        Some(self.coerce_to(checked, ty, e.span)?)
                    }
                    (ty, None) => {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "expected return value of type `{}`",
                                self.types.type_name(ty)
                            ),
                        ));
                    }
                };
                self.reachable = false;
                Ok(vec![TypedStmt::Return { value: ret_val }])
            }
            Stmt::Match(m) => {
                let (scrutinee, consumes_scrutinee, arms, _) = self.check_match(m, false, None)?;
                Ok(vec![TypedStmt::Match {
                    scrutinee,
                    consumes_scrutinee,
                    arms,
                }])
            }
            Stmt::Expr { expr, .. } => {
                let e = self.check_expr(expr, None)?;
                Ok(vec![TypedStmt::Expr(e)])
            }
        }
    }

    fn check_asm_block(&mut self, asm_block: &AsmBlock) -> Result<Vec<TypedAsmPart>, CompileError> {
        let raw = &asm_block.raw;
        let bytes = raw.as_bytes();
        let mut parts = Vec::new();
        let mut raw_start = 0usize;
        let mut i = 0usize;

        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else if bytes[i] == b'\n' {
                        break;
                    } else {
                        i += 1;
                    }
                }
            } else if b == b';' || (b == b'/' && bytes.get(i + 1) == Some(&b'/')) {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else if b == b'[' {
                let bracket_start = i;
                let double_deref = bytes.get(i + 1) == Some(&b'[');
                let inner_start = i + if double_deref { 2 } else { 1 };
                let mut scan = inner_start;
                let mut found_end = None;
                while scan < bytes.len() {
                    if bytes[scan] == b']' {
                        if double_deref {
                            if bytes.get(scan + 1) == Some(&b']') {
                                found_end = Some((scan, scan + 2));
                                break;
                            }
                            return Err(CompileError::new(
                                asm_block.span,
                                "mismatched ']' in `[[...]]` asm operand",
                            ));
                        } else {
                            found_end = Some((scan, scan + 1));
                            break;
                        }
                    } else if bytes[scan] == b'\n' || bytes[scan] == b'[' {
                        return Err(CompileError::new(
                            asm_block.span,
                            "malformed `[...]` operand in `asm` block",
                        ));
                    }
                    scan += 1;
                }
                let Some((inner_end, bracket_end)) = found_end else {
                    return Err(CompileError::new(
                        asm_block.span,
                        "unclosed `[` operand in `asm` block",
                    ));
                };
                let inner = raw[inner_start..inner_end].trim();
                if let Some(slot_part) =
                    self.try_resolve_asm_slot(inner, double_deref, asm_block.span)?
                {
                    if bracket_start > raw_start {
                        parts.push(TypedAsmPart::Raw(raw[raw_start..bracket_start].to_string()));
                    }
                    parts.push(slot_part);
                    raw_start = bracket_end;
                }
                i = bracket_end;
            } else {
                i += 1;
            }
        }
        if raw_start < raw.len() {
            parts.push(TypedAsmPart::Raw(raw[raw_start..].to_string()));
        }
        Ok(parts)
    }

    fn try_resolve_asm_slot(
        &self,
        inner: &str,
        double_deref: bool,
        span: Span,
    ) -> Result<Option<TypedAsmPart>, CompileError> {
        if inner.is_empty() {
            return Err(CompileError::new(span, "empty `[]` operand in `asm` block"));
        }
        // Raw TASM register/address forms (`[FP+off]`, `[PC-off]`, `[0]`, `[__sys_blk]`, `[__ro_f_0]`, etc.).
        if inner.starts_with("__")
            || inner == "FP"
            || inner == "PC"
            || inner.starts_with("FP+")
            || inner.starts_with("FP-")
            || inner.starts_with("PC+")
            || inner.starts_with("PC-")
            || inner.starts_with("fp9(")
            || inner.starts_with("fp27(")
            || inner.starts_with("abs9(")
            || inner.starts_with("abs27(")
            || inner.starts_with("rel9(")
            || inner.starts_with("rel27(")
            || inner.starts_with("rel(")
            || inner.starts_with(|c: char| c.is_ascii_digit() || c == '-')
        {
            return Ok(None);
        }

        // Parse `<ident> ('.' <ident>)* (('+' | '-') <int>)?`
        let (path_str, extra_off) = if let Some(pos) = inner.find(['+', '-']) {
            let sign = if inner.as_bytes()[pos] == b'-' {
                -1i64
            } else {
                1i64
            };
            let off_str = inner[pos + 1..].trim();
            let mag = off_str.parse::<i64>().map_err(|_| {
                CompileError::new(
                    span,
                    format!("invalid offset expression in `asm` operand `[{inner}]`"),
                )
            })?;
            (inner[..pos].trim(), sign * mag)
        } else {
            (inner, 0)
        };

        let mut segs = path_str.split('.').map(str::trim);
        let Some(base_name) = segs.next() else {
            return Err(CompileError::new(
                span,
                format!("invalid `asm` operand `[{inner}]`"),
            ));
        };
        let (root, is_global, mut cur_ty, is_indirect_param) =
            if let Some(entry) = self.lookup_local_only(base_name) {
                if !self.init.must_live.contains(&entry.id) {
                    return Err(CompileError::new(
                        span,
                        format!("variable '{base_name}' in `asm` may be uninitialized or moved"),
                    ));
                }
                let loc = &self.locals[entry.id.0];
                let ind = loc.is_param && (loc.is_var || loc.ty.is_composite());
                (entry.id, false, entry.ty, ind)
            } else if let Some(entry) = self.lookup_global(base_name, span)? {
                (entry.id, true, entry.ty, false)
            } else {
                return Err(CompileError::new(
                    span,
                    format!("unknown variable '{base_name}' in `asm` operand"),
                ));
            };

        let mut field_offset = 0i64;
        for fname in segs {
            let Type::Struct(sid) = cur_ty else {
                return Err(CompileError::new(
                    span,
                    format!(
                        "cannot access field '{fname}' on non-struct `{}` in `asm`",
                        self.types.type_name(cur_ty)
                    ),
                ));
            };
            let sdef = &self.types.structs[sid.0];
            let Some(fdef) = sdef.fields.iter().find(|f| f.name == fname) else {
                return Err(CompileError::new(
                    span,
                    format!("struct `{}` has no field '{fname}'", sdef.name),
                ));
            };
            if sdef.owner_mod != self.scope.mod_id && !fdef.is_pub {
                return Err(CompileError::new(
                    span,
                    format!("field '{fname}' of struct `{}` is private", sdef.name),
                ));
            }
            field_offset += i64::from(fdef.offset_trits);
            cur_ty = fdef.ty;
        }

        if double_deref && is_indirect_param && (field_offset + extra_off != 0) {
            return Err(CompileError::new(
                span,
                "cannot double-dereference `[arg.field]` with non-zero offset in `asm`; copy pointer to a local first",
            ));
        }

        Ok(Some(TypedAsmPart::Slot {
            root,
            is_global,
            field_offset,
            double_deref,
            extra_trit_offset: extra_off,
        }))
    }

    fn alloc_local(&mut self, bind: &BindingStmt, ty: Type) -> VarId {
        let id = VarId(self.locals.len());
        let is_var = bind.mutability == Mutability::Var;
        self.locals.push(TypedVar {
            id,
            name: bind.name.clone(),
            ty,
            is_var,
            is_param: false,
            is_move_param: false,
            is_borrowed_ptr: false,
        });
        self.local_scopes.last_mut().unwrap().insert(
            bind.name.clone(),
            VarEntry {
                id,
                ty,
                is_var,
                is_global: false,
                is_move_param: false,
            },
        );
        if self.types.needs_drop(ty) {
            if let Some(scope_vec) = self.block_owned_stack.last_mut() {
                scope_vec.push(id);
            }
        }
        id
    }

    fn alloc_pattern_binding(
        &mut self,
        name: &str,
        ty: Type,
        span: Span,
    ) -> Result<VarId, CompileError> {
        if self.name_in_current_scope(name) {
            return Err(CompileError::new(
                span,
                format!("duplicate pattern binding '{name}'"),
            ));
        }
        let id = VarId(self.locals.len());
        self.locals.push(TypedVar {
            id,
            name: name.to_string(),
            ty,
            is_var: false,
            is_param: false,
            is_move_param: false,
            is_borrowed_ptr: false,
        });
        self.local_scopes.last_mut().unwrap().insert(
            name.to_string(),
            VarEntry {
                id,
                ty,
                is_var: false,
                is_global: false,
                is_move_param: false,
            },
        );
        self.init.mark_init(id);
        Ok(id)
    }

    fn check_match(
        &mut self,
        m: &MatchNode,
        as_expr: bool,
        hint: Option<Type>,
    ) -> Result<(TypedExpr, bool, Vec<TypedMatchArm>, Option<Type>), CompileError> {
        let scr_is_move = matches!(unwrap_parens(&m.scrutinee).kind, ExprKind::Move(_));
        let scr = if scr_is_move {
            self.check_expr_consume(&m.scrutinee, None)?
        } else {
            self.check_expr(&m.scrutinee, None)?
        };
        if scr.ty == Type::Unit {
            return Err(CompileError::new(
                m.scrutinee.span,
                "cannot `match` on `unit` expression",
            ));
        }
        let consumes_scrutinee = !matches!(
            scr.kind,
            TypedExprKind::Var { .. }
                | TypedExprKind::FieldAccess { .. }
                | TypedExprKind::Index { .. }
                | TypedExprKind::Deref { .. }
        );

        let mut seen_trit = [false; 3];
        let mut seen_bool = [false; 2];
        let mut seen_ints: HashSet<i64> = HashSet::new();
        let mut seen_variants: Vec<bool> = match scr.ty {
            Type::Enum(eid) => vec![false; self.types.enums[eid.0].variants.len()],
            _ => Vec::new(),
        };
        let mut saw_wildcard = false;
        let mut has_non_exhaustive_pat = false;

        let after_scr_init = self.init.clone();
        let after_scr_reach = self.reachable;
        let mut reachable_inits: Vec<InitState> = Vec::new();
        let mut result_ty: Option<Type> = None;
        let mut typed_arms = Vec::with_capacity(m.arms.len());

        for arm in &m.arms {
            if saw_wildcard {
                return Err(CompileError::new(
                    arm.span,
                    "unreachable match arm after `_` wildcard",
                ));
            }
            self.init = after_scr_init.clone();
            self.reachable = after_scr_reach;

            self.local_scopes.push(HashMap::new());
            self.func_scopes.push(HashMap::new());
            let mut pat_owned_locals: Vec<VarId> = Vec::new();

            let normalized;
            let pattern = match &arm.pattern {
                Pattern::Name { name, span }
                    if matches!(name.as_str(), "Ok" | "Err")
                        && matches!(scr.ty,Type::Enum(id) if self.types.result_types(id).is_some()) =>
                {
                    normalized = Pattern::Path {
                        path: vec![name.clone()],
                        bindings: vec![],
                        has_parens: false,
                        span: *span,
                    };
                    &normalized
                }
                p => p,
            };
            let pat_res: Result<TypedPattern, CompileError> = (|| match pattern {
                Pattern::Wildcard(_) => {
                    saw_wildcard = true;
                    Ok(TypedPattern::Wildcard)
                }
                Pattern::BoolLit { value, span } => {
                    if scr.ty != Type::Bool {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "bool pattern incompatible with scrutinee type `{}`",
                                self.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    let idx = usize::from(*value);
                    if seen_bool[idx] {
                        return Err(CompileError::new(*span, "duplicate bool match arm"));
                    }
                    seen_bool[idx] = true;
                    Ok(TypedPattern::Bool(*value))
                }
                Pattern::TritLit {
                    raw,
                    single_trit,
                    span,
                } => {
                    if *single_trit && scr.ty == Type::Trit {
                        let val = match raw.as_str() {
                            "-" => -1,
                            "0" => 0,
                            "+" => 1,
                            _ => unreachable!(),
                        };
                        let idx = (val + 1) as usize;
                        if seen_trit[idx] {
                            return Err(CompileError::new(*span, "duplicate trit match arm"));
                        }
                        seen_trit[idx] = true;
                        Ok(TypedPattern::Trit(val))
                    } else if scr.ty.is_int() {
                        let val = parse_bt_digits(raw).ok_or_else(|| {
                            CompileError::new(*span, "balanced ternary literal out of range")
                        })?;
                        let (lo, hi) = scr.ty.int_bounds().unwrap();
                        if !(lo..=hi).contains(&val) {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "pattern `0t{raw}` out of range for `{}`",
                                    self.types.type_name(scr.ty)
                                ),
                            ));
                        }
                        let v = val as i64;
                        if !seen_ints.insert(v) {
                            return Err(CompileError::new(
                                *span,
                                "duplicate integer match pattern",
                            ));
                        }
                        Ok(TypedPattern::Int(v))
                    } else {
                        Err(CompileError::new(
                            *span,
                            format!(
                                "balanced ternary pattern incompatible with `{}`",
                                self.types.type_name(scr.ty)
                            ),
                        ))
                    }
                }
                Pattern::IntLit {
                    negative,
                    raw,
                    span,
                } => {
                    if !scr.ty.is_int() {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "integer pattern incompatible with scrutinee type `{}`",
                                self.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    let mag = raw
                        .parse::<i128>()
                        .map_err(|_| CompileError::new(*span, "integer literal exceeds i128"))?;
                    let val = if *negative { -mag } else { mag };
                    let (lo, hi) = scr.ty.int_bounds().unwrap();
                    if !(lo..=hi).contains(&val) {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "integer pattern {val} out of range for `{}`",
                                self.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    if scr.ty == Type::Trit {
                        let v = val as i8;
                        let idx = (v + 1) as usize;
                        if seen_trit[idx] {
                            return Err(CompileError::new(*span, "duplicate trit match arm"));
                        }
                        seen_trit[idx] = true;
                        Ok(TypedPattern::Trit(v))
                    } else {
                        let v = val as i64;
                        if !seen_ints.insert(v) {
                            return Err(CompileError::new(
                                *span,
                                "duplicate integer match pattern",
                            ));
                        }
                        Ok(TypedPattern::Int(v))
                    }
                }
                Pattern::Name { name, span } => {
                    has_non_exhaustive_pat = true;
                    if let Some(sig) = self.lookup_func(name, *span)? {
                        if self.in_global_init {
                            return Err(CompileError::new(
                                *span,
                                "predicate match patterns are not allowed in global initializers",
                            ));
                        }
                        if sig.params.len() != 1
                            || sig.params[0].0 != ParamMode::Val
                            || sig.return_type != Type::Bool
                            || !self.types.can_implicit_widen(scr.ty, sig.params[0].2)
                        {
                            return Err(CompileError::new(
                                    *span,
                                    format!(
                                        "predicate function '{name}' must take 1 `val` parameter compatible with `{}` and return `bool`",
                                        self.types.type_name(scr.ty)
                                    ),
                                ));
                        }
                        return Ok(TypedPattern::Predicate {
                            func: sig.id,
                            widen_to: sig.params[0].2,
                        });
                    }
                    if let Some(entry) = self
                        .lookup_local_only(name)
                        .cloned()
                        .or(self.lookup_global(name, *span)?)
                    {
                        if entry.is_var {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "match pattern variable '{name}' must be an immutable `val`"
                                ),
                            ));
                        }
                        if !entry.is_global && !self.init.must_live.contains(&entry.id) {
                            return Err(CompileError::new(
                                *span,
                                format!("constant '{name}' may be uninitialized or moved in match pattern"),
                            ));
                        }
                        let eq_ok = if entry.ty == scr.ty {
                            match scr.ty {
                                Type::Enum(eid) => self.types.is_unit_only_enum(eid),
                                Type::Struct(_) => false,
                                _ => true,
                            }
                        } else {
                            scr.ty.is_int()
                                && entry.ty.is_int()
                                && scr.ty.unify_numeric(entry.ty).is_some()
                        };
                        if !eq_ok {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "constant '{name}' of type `{}` cannot match `{}`",
                                    self.types.type_name(entry.ty),
                                    self.types.type_name(scr.ty)
                                ),
                            ));
                        }
                        return Ok(TypedPattern::ConstVar {
                            id: entry.id,
                            is_global: entry.is_global,
                            ty: entry.ty,
                        });
                    }
                    Err(CompileError::new(
                        *span,
                        format!("unknown constant or predicate '{name}' in match pattern"),
                    ))
                }
                Pattern::Path {
                    path,
                    bindings,
                    has_parens,
                    span,
                } => {
                    if *has_parens && bindings.is_empty() {
                        return Err(CompileError::new(
                            *span,
                            "unit enum variant pattern must omit '()'",
                        ));
                    }
                    // Could be qualified constant/predicate (no parens) or enum variant path!
                    if !*has_parens && path.len() >= 2 {
                        if let Ok(mod_id) = resolve_module_path(
                            self.scope,
                            self.all_scopes,
                            &path[..path.len() - 1],
                            *span,
                        ) {
                            let sym = path.last().unwrap();
                            let tscope = &self.all_scopes[mod_id.0];
                            if let Some(gb) = tscope.export_globals.get(sym) {
                                has_non_exhaustive_pat = true;
                                let entry = gb.resolve(*span)?;
                                if entry.is_var {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "match pattern global '{}' must be an immutable `val`",
                                            path.join(".")
                                        ),
                                    ));
                                }
                                return Ok(TypedPattern::ConstVar {
                                    id: entry.id,
                                    is_global: true,
                                    ty: entry.ty,
                                });
                            }
                            if let Some(fb) = tscope.export_funcs.get(sym) {
                                has_non_exhaustive_pat = true;
                                if self.in_global_init {
                                    return Err(CompileError::new(
                                        *span,
                                        "predicate match patterns are not allowed in global initializers",
                                    ));
                                }
                                let sig = fb.resolve(*span)?;
                                if sig.params.len() != 1
                                    || sig.params[0].0 != ParamMode::Val
                                    || sig.return_type != Type::Bool
                                    || !self.types.can_implicit_widen(scr.ty, sig.params[0].2)
                                {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "predicate function '{}' must take 1 `val` parameter compatible with `{}` and return `bool`",
                                            path.join("."),
                                            self.types.type_name(scr.ty)
                                        ),
                                    ));
                                }
                                return Ok(TypedPattern::Predicate {
                                    func: sig.id,
                                    widen_to: sig.params[0].2,
                                });
                            }
                        }
                    }

                    let enum_path = &path[..path.len() - 1];
                    let variant = path.last().unwrap();
                    let enum_ty = if (enum_path.is_empty()
                        || (enum_path.len() == 1 && enum_path[0] == "Result"))
                        && matches!(scr.ty,Type::Enum(id) if self.types.result_types(id).is_some())
                    {
                        scr.ty
                    } else if enum_path.is_empty() {
                        return Err(CompileError::new(
                            *span,
                            "unqualified variant requires a Result scrutinee",
                        ));
                    } else {
                        resolve_type_path(
                            enum_path,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            false,
                            *span,
                        )?
                    };
                    let Type::Enum(eid) = enum_ty else {
                        return Err(CompileError::new(
                            *span,
                            format!("`{}` is not an enum type", enum_path.join(".")),
                        ));
                    };
                    if Type::Enum(eid) != scr.ty {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "enum pattern `{}.{}` does not match scrutinee type `{}`",
                                enum_path.join("."),
                                variant,
                                self.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    let vdef = self.types.enums[eid.0]
                        .variants
                        .iter()
                        .enumerate()
                        .find(|(_, v)| &v.name == variant)
                        .map(|(idx, v)| (idx, v.clone()));
                    let Some((vidx, vdef)) = vdef else {
                        return Err(CompileError::new(
                            *span,
                            format!("enum '{}' has no variant '{variant}'", enum_path.join(".")),
                        ));
                    };
                    if seen_variants[vidx] {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "duplicate match arm for '{}.{variant}'",
                                enum_path.join(".")
                            ),
                        ));
                    }
                    seen_variants[vidx] = true;
                    if bindings.len() != vdef.fields.len() {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "variant '{}.{variant}' expects {} pattern bindings, found {}",
                                enum_path.join("."),
                                vdef.fields.len(),
                                bindings.len()
                            ),
                        ));
                    }
                    let mut typed_bindings = Vec::with_capacity(bindings.len());
                    for (b, fdef) in bindings.iter().zip(&vdef.fields) {
                        match b {
                            PatternBinding::Wildcard(_) => {
                                typed_bindings.push((fdef.offset_trits, None, fdef.ty));
                            }
                            PatternBinding::Ident(bname, bspan) => {
                                if self.in_global_init {
                                    return Err(CompileError::new(
                                        *bspan,
                                        "enum pattern bindings are not allowed in global initializers",
                                    ));
                                }
                                if self.types.is_move(fdef.ty) && !consumes_scrutinee {
                                    return Err(CompileError::new(
                                        *bspan,
                                        format!(
                                            "cannot move non-Copy payload '{bname}' out of borrowed enum; use `match move ...` or `_`"
                                        ),
                                    ));
                                }
                                let bid = self.alloc_pattern_binding(bname, fdef.ty, *bspan)?;
                                if self.types.needs_drop(fdef.ty) {
                                    pat_owned_locals.push(bid);
                                }
                                typed_bindings.push((fdef.offset_trits, Some(bid), fdef.ty));
                            }
                        }
                    }
                    Ok(TypedPattern::EnumVariant {
                        enum_id: eid,
                        variant_idx: vidx,
                        bindings: typed_bindings,
                    })
                }
            })();

            let typed_pat = match pat_res {
                Ok(p) => p,
                Err(e) => {
                    self.func_scopes.pop();
                    self.local_scopes.pop();
                    return Err(e);
                }
            };

            let body_res = match &arm.body {
                MatchBody::Expr(e) => {
                    if as_expr {
                        self.check_expr_consume(e, hint.or(result_ty))
                            .map(|checked| {
                                (
                                    TypedBlock {
                                        owned_locals: Vec::new(),
                                        stmts: Vec::new(),
                                    },
                                    Some(checked),
                                    e.span,
                                )
                            })
                    } else {
                        self.check_expr(e, None).map(|checked| {
                            (
                                TypedBlock {
                                    owned_locals: Vec::new(),
                                    stmts: vec![TypedStmt::Expr(checked)],
                                },
                                None,
                                e.span,
                            )
                        })
                    }
                }
                MatchBody::Block(b) => {
                    if as_expr {
                        self.check_value_block_ctx(b, hint.or(result_ty), true)
                            .map(|(tb, val)| {
                                let s = val.span;
                                (tb, Some(val), s)
                            })
                    } else {
                        self.check_block(b).map(|tb| (tb, None, b.span))
                    }
                }
            };

            self.func_scopes.pop();
            self.local_scopes.pop();

            let (body, arm_res, arm_span) = body_res?;
            if as_expr {
                let checked = arm_res.as_ref().unwrap();
                result_ty = Some(match result_ty {
                    None => checked.ty,
                    Some(prev) => self.types.unify_branch(prev, checked.ty).ok_or_else(|| {
                        CompileError::new(
                            arm_span,
                            format!(
                                "match arm type `{}` incompatible with `{}`",
                                self.types.type_name(checked.ty),
                                self.types.type_name(prev)
                            ),
                        )
                    })?,
                });
            }
            if self.reachable {
                reachable_inits.push(self.init.clone());
            }
            typed_arms.push(TypedMatchArm {
                pattern: typed_pat,
                pattern_owned_locals: pat_owned_locals,
                body,
                result: arm_res,
            });
        }

        let naturally_exhaustive = !has_non_exhaustive_pat
            && match scr.ty {
                Type::Trit => seen_trit.iter().all(|&b| b),
                Type::Bool => seen_bool.iter().all(|&b| b),
                Type::Enum(_) => seen_variants.iter().all(|&b| b),
                _ => false,
            };
        if !saw_wildcard && !naturally_exhaustive {
            return Err(CompileError::new(
                m.span,
                format!(
                    "non-exhaustive `match` on `{}` (cover all values or include `_`)",
                    self.types.type_name(scr.ty)
                ),
            ));
        }

        if !reachable_inits.is_empty() {
            self.init = InitState::join_all(&reachable_inits);
            self.reachable = true;
        } else {
            self.reachable = false;
        }
        if as_expr {
            let final_ty = result_ty.ok_or_else(|| {
                CompileError::new(m.span, "match expression must contain at least one arm")
            })?;
            for arm in &mut typed_arms {
                if let Some(res) = arm.result.take() {
                    let span = res.span;
                    arm.result = Some(self.coerce_to(res, final_ty, span)?);
                }
            }
        }
        Ok((scr, consumes_scrutinee, typed_arms, result_ty))
    }

    fn is_untyped_literal(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::IntLit(_) | ExprKind::FloatLit(_) | ExprKind::NullLit => true,
            ExprKind::TritLit {
                single_trit: false, ..
            } => true,
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: inner,
            } => matches!(inner.kind, ExprKind::IntLit(_) | ExprKind::FloatLit(_)),
            _ => false,
        }
    }

    fn needs_type_hint(expr: &Expr) -> bool {
        Self::is_untyped_literal(expr)
            || matches!(&expr.kind, ExprKind::VecLit(_) | ExprKind::VecRepeat { .. })
    }

    fn check_mutable_lvalue_arg(
        &mut self,
        expr: &Expr,
    ) -> Result<(Option<PlacePath>, TypedExpr), CompileError> {
        let mut ast_steps: Vec<AssignStep> = Vec::new();
        let mut cur = expr;
        let base_root = loop {
            let cur_span = cur.span;
            match &cur.kind {
                ExprKind::Ident(base) => break AssignRoot::Ident(base.clone()),
                ExprKind::Unary {
                    op: UnaryOp::Deref,
                    expr: ptr,
                } => break AssignRoot::Deref(ptr.clone()),
                ExprKind::MemberAccess { target, member } => {
                    ast_steps.push(AssignStep::Field(member.clone(), cur_span));
                    cur = target;
                }
                ExprKind::Index { target, index } => {
                    ast_steps.push(AssignStep::Index((**index).clone(), cur_span));
                    cur = target;
                }
                _ => {
                    return Err(CompileError::new(
                        expr.span,
                        "`var` argument must be an addressable mutable variable, field, or vector element",
                    ));
                }
            }
        };
        ast_steps.reverse();
        let target = AssignTarget {
            root: base_root,
            steps: ast_steps,
            span: expr.span,
        };
        let (place, path_opt, is_fully_var, label_name) = self.resolve_assign_place(&target)?;
        if let Some(ref p) = path_opt {
            self.check_exclusive_borrow(p, expr.span, "mutably borrow")?;
        }
        let mut typed = match &place.root {
            TypedPlaceRoot::Var { id, is_global } => {
                if !*is_global && !self.init.must_live.contains(id) {
                    return Err(CompileError::new(
                        expr.span,
                        format!("variable '{label_name}' used before initialization or after move"),
                    ));
                }
                let base_ty = if *is_global {
                    self.globals[id.0].ty
                } else {
                    self.locals[id.0].ty
                };
                TypedExpr {
                    kind: TypedExprKind::Var {
                        id: *id,
                        is_global: *is_global,
                    },
                    ty: base_ty,
                    span: expr.span,
                }
            }
            TypedPlaceRoot::Deref(ptr_typed) => {
                let Type::Ptr(pid) = ptr_typed.ty else {
                    unreachable!("checked ptr deref")
                };
                let elem_ty = self.types.ptrs[pid.0].elem;
                TypedExpr {
                    kind: TypedExprKind::Deref {
                        ptr: ptr_typed.clone(),
                    },
                    ty: elem_ty,
                    span: expr.span,
                }
            }
        };
        if !is_fully_var {
            return Err(CompileError::new(
                expr.span,
                "cannot pass immutable `val` variable or field to `var` parameter",
            ));
        }

        let dummy_steps: Vec<PathStep> =
            path_opt
                .as_ref()
                .map(|p| p.steps.clone())
                .unwrap_or_else(|| {
                    place
                        .steps
                        .iter()
                        .enumerate()
                        .map(|(i, s)| match s {
                            TypedPlaceStep::StaticOffset(_) => PathStep::Field(i),
                            TypedPlaceStep::DynamicIndex { .. }
                            | TypedPlaceStep::ListDynamicIndex { .. } => PathStep::DynIndex,
                        })
                        .collect()
                });
        for (step, _ps) in place.steps.iter().zip(dummy_steps) {
            match step {
                TypedPlaceStep::StaticOffset(off) => {
                    if let Type::Struct(sid) = typed.ty {
                        let (fidx, fdef) = self.types.structs[sid.0]
                            .fields
                            .iter()
                            .enumerate()
                            .find(|(_, f)| f.offset_trits == *off)
                            .expect("checked struct field offset");
                        typed = TypedExpr {
                            kind: TypedExprKind::FieldAccess {
                                base: Box::new(typed),
                                field_idx: fidx,
                                offset_trits: *off,
                            },
                            ty: fdef.ty,
                            span: expr.span,
                        };
                    } else if let Type::Vec(vid) = typed.ty {
                        let vdef = self.types.vecs[vid.0].clone();
                        let k = *off / vdef.elem_width_trits.max(1);
                        typed = TypedExpr {
                            kind: TypedExprKind::Index {
                                target: Box::new(typed),
                                index: Box::new(TypedExpr {
                                    kind: TypedExprKind::IntConst(i64::from(k)),
                                    ty: Type::I27,
                                    span: expr.span,
                                }),
                                len: vdef.len,
                                elem_width_trits: vdef.elem_width_trits,
                                const_index: Some(k),
                            },
                            ty: vdef.elem,
                            span: expr.span,
                        };
                    }
                }
                TypedPlaceStep::DynamicIndex {
                    index,
                    len,
                    elem_width_trits,
                } => {
                    let Type::Vec(vid) = typed.ty else {
                        unreachable!("checked vec dyn index step")
                    };
                    let elem_ty = self.types.vecs[vid.0].elem;
                    typed = TypedExpr {
                        kind: TypedExprKind::Index {
                            target: Box::new(typed),
                            index: index.clone(),
                            len: *len,
                            elem_width_trits: *elem_width_trits,
                            const_index: None,
                        },
                        ty: elem_ty,
                        span: expr.span,
                    };
                }
                TypedPlaceStep::ListDynamicIndex {
                    index,
                    elem_width_trits,
                } => {
                    let Type::List(lid) = typed.ty else {
                        unreachable!("checked list dyn index step")
                    };
                    let elem_ty = self.types.lists[lid.0].elem;
                    typed = TypedExpr {
                        kind: TypedExprKind::ListIndex {
                            target: Box::new(typed),
                            index: index.clone(),
                            elem_width_trits: *elem_width_trits,
                        },
                        ty: elem_ty,
                        span: expr.span,
                    };
                }
            }
        }
        Ok((path_opt, typed))
    }

    fn extract_path_from_typed_expr(&self, expr: &TypedExpr) -> Option<PlacePath> {
        let mut steps = Vec::new();
        let mut cur = expr;
        loop {
            match &cur.kind {
                TypedExprKind::Var { id, is_global } => {
                    steps.reverse();
                    return Some(PlacePath {
                        root: (*id, *is_global),
                        steps,
                    });
                }
                TypedExprKind::FieldAccess {
                    base, field_idx, ..
                } => {
                    steps.push(PathStep::Field(*field_idx));
                    cur = base;
                }
                TypedExprKind::Index {
                    target,
                    const_index,
                    ..
                } => {
                    if let Some(k) = const_index {
                        steps.push(PathStep::ConstIndex(*k));
                    } else {
                        steps.push(PathStep::DynIndex);
                    }
                    cur = target;
                }
                TypedExprKind::ListIndex { target, .. } => {
                    steps.push(PathStep::DynIndex);
                    cur = target;
                }
                _ => return None,
            }
        }
    }

    fn validate_mutable_lvalue_from_typed(
        &self,
        expr: &TypedExpr,
    ) -> Result<Option<PlacePath>, CompileError> {
        let mut steps = Vec::new();
        let mut cur = expr;
        loop {
            match &cur.kind {
                TypedExprKind::Var { id, is_global } => {
                    let root_is_var = if *is_global {
                        self.globals[id.0].is_var
                    } else {
                        self.locals[id.0].is_var
                    };
                    if !root_is_var {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot pass immutable `val` variable or field to `var` parameter",
                        ));
                    }
                    steps.reverse();
                    let path = PlacePath {
                        root: (*id, *is_global),
                        steps,
                    };
                    self.check_exclusive_borrow(&path, expr.span, "mutably borrow")?;
                    return Ok(Some(path));
                }
                TypedExprKind::Deref { ptr } => {
                    let Type::Ptr(pid) = ptr.ty else {
                        unreachable!();
                    };
                    let pdef = self.types.ptr_def(pid);
                    if !pdef.is_var || pdef.nullable {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot pass non-`var` or nullable pointer dereference to `var` parameter",
                        ));
                    }
                    return Ok(None);
                }
                TypedExprKind::FieldAccess {
                    base, field_idx, ..
                } => {
                    let Type::Struct(sid) = base.ty else {
                        return Err(CompileError::new(
                            expr.span,
                            "`var` argument must be an addressable mutable variable, field, or vector element",
                        ));
                    };
                    let fdef = &self.types.structs[sid.0].fields[*field_idx];
                    if !fdef.is_var {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot pass immutable `val` variable or field to `var` parameter",
                        ));
                    }
                    steps.push(PathStep::Field(*field_idx));
                    cur = base;
                }
                TypedExprKind::Index {
                    target,
                    const_index,
                    ..
                } => {
                    if let Some(k) = const_index {
                        steps.push(PathStep::ConstIndex(*k));
                    } else {
                        steps.push(PathStep::DynIndex);
                    }
                    cur = target;
                }
                TypedExprKind::ListIndex { target, .. } => {
                    steps.push(PathStep::DynIndex);
                    cur = target;
                }
                _ => {
                    return Err(CompileError::new(
                        expr.span,
                        "`var` argument must be an addressable mutable variable, field, or vector element",
                    ));
                }
            }
        }
    }

    fn check_call_with_args(
        &mut self,
        sig: &FuncSig,
        display_name: &str,
        arg_exprs: &[&Expr],
        prechecked_first: Option<TypedExpr>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if self.in_global_init {
            return Err(CompileError::new(
                span,
                "function calls are not allowed in global initializers",
            ));
        }
        if sig.params.len() != arg_exprs.len() {
            return Err(CompileError::new(
                span,
                format!(
                    "callable '{display_name}' expects {} arguments, found {}",
                    sig.params.len(),
                    arg_exprs.len()
                ),
            ));
        }

        let mut typed_args = Vec::with_capacity(arg_exprs.len());
        let mut arg_paths: Vec<(usize, bool, Type, PlacePath)> = Vec::new();
        let mut pre_first = prechecked_first;
        let saved_borrows = self.active_borrows.len();

        let args_res: Result<(), CompileError> = (|| {
            for (idx, (arg, (pmode, _, pty))) in arg_exprs.iter().zip(&sig.params).enumerate() {
                match pmode {
                    ParamMode::Var => {
                        let (path_opt, typed) = if idx == 0 {
                            if let Some(pf) = pre_first.take() {
                                let p_opt = self.validate_mutable_lvalue_from_typed(&pf)?;
                                (p_opt, pf)
                            } else {
                                self.check_mutable_lvalue_arg(arg)?
                            }
                        } else {
                            self.check_mutable_lvalue_arg(arg)?
                        };
                        if typed.ty != *pty {
                            return Err(CompileError::new(
                                arg.span,
                                format!(
                                    "`var` parameter prohibits implicit widening: expected `{}`, found `{}`",
                                    self.types.type_name(*pty),
                                    self.types.type_name(typed.ty)
                                ),
                            ));
                        }
                        if let Some(path) = path_opt {
                            arg_paths.push((idx, true, *pty, path.clone()));
                            self.active_borrows.push(ActiveBorrow {
                                path,
                                exclusive: false,
                                reason: "mutable call argument",
                            });
                        }
                        typed_args.push(typed);
                    }
                    ParamMode::Move => {
                        let checked = if idx == 0 {
                            if let Some(pf) = pre_first.take() {
                                if self.types.is_move(pf.ty)
                                    && matches!(
                                        pf.kind,
                                        TypedExprKind::Var { .. }
                                            | TypedExprKind::FieldAccess { .. }
                                            | TypedExprKind::Index { .. }
                                            | TypedExprKind::Deref { .. }
                                    )
                                {
                                    return Err(CompileError::new(
                                        arg.span,
                                        format!(
                                            "method consumes `move self` of non-Copy type `{}`; write `(move ...)`",
                                            self.types.type_name(pf.ty)
                                        ),
                                    ));
                                }
                                pf
                            } else {
                                self.check_expr_consume(arg, Some(*pty))?
                            }
                        } else {
                            self.check_expr_consume(arg, Some(*pty))?
                        };
                        if let TypedExprKind::Move { id } = checked.kind {
                            arg_paths.push((
                                idx,
                                true,
                                *pty,
                                PlacePath {
                                    root: (id, false),
                                    steps: Vec::new(),
                                },
                            ));
                        }
                        typed_args.push(self.coerce_to(checked, *pty, arg.span)?);
                    }
                    ParamMode::Val => {
                        let checked = if idx == 0 {
                            if let Some(pf) = pre_first.take() {
                                if matches!(unwrap_parens(arg).kind, ExprKind::Move(_)) {
                                    return Err(CompileError::new(
                                        arg.span,
                                        "cannot pass `move` to borrowed `self` parameter",
                                    ));
                                }
                                pf
                            } else {
                                self.check_expr(arg, Some(*pty))?
                            }
                        } else {
                            self.check_expr(arg, Some(*pty))?
                        };
                        if let Some(path) = self.extract_path_from_typed_expr(&checked) {
                            if self.types.is_move(*pty) {
                                self.active_borrows.push(ActiveBorrow {
                                    path: path.clone(),
                                    exclusive: false,
                                    reason: "borrowed call argument",
                                });
                            }
                            arg_paths.push((idx, false, *pty, path));
                        }
                        typed_args.push(self.coerce_to(checked, *pty, arg.span)?);
                    }
                }
            }
            Ok(())
        })();
        self.active_borrows.truncate(saved_borrows);
        args_res?;

        // Enforce §5.2 exclusive mutable borrow / move exclusivity invariant within this call.
        for a in 0..arg_paths.len() {
            for b in (a + 1)..arg_paths.len() {
                let (_, a_excl, _, ref a_path) = arg_paths[a];
                let (_, b_excl, _, ref b_path) = arg_paths[b];
                if (a_excl || b_excl) && paths_overlap(a_path, b_path) {
                    return Err(CompileError::new(
                        span,
                        "cannot pass overlapping mutable `var` or `move` arguments to the same call",
                    ));
                }
            }
        }

        Ok(TypedExpr {
            kind: TypedExprKind::Call {
                func: sig.id,
                args: typed_args,
            },
            ty: sig.return_type,
            span,
        })
    }

    fn finish_cmp3(
        &self,
        lt: TypedExpr,
        rt: TypedExpr,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if !lt.ty.is_int() || !rt.ty.is_int() {
            return Err(CompileError::new(
                span,
                format!(
                    "`cmp` requires balanced integer operands, found `{}` and `{}`",
                    self.types.type_name(lt.ty),
                    self.types.type_name(rt.ty)
                ),
            ));
        }
        let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
            CompileError::new(
                span,
                format!(
                    "incompatible operand types `{}` and `{}` for `cmp`",
                    self.types.type_name(lt.ty),
                    self.types.type_name(rt.ty)
                ),
            )
        })?;
        let l_span = lt.span;
        let r_span = rt.span;
        let l = self.coerce_to(lt, common, l_span)?;
        let r = self.coerce_to(rt, common, r_span)?;
        Ok(TypedExpr {
            kind: TypedExprKind::Cmp3 {
                lhs: Box::new(l),
                rhs: Box::new(r),
            },
            ty: Type::Trit,
            span,
        })
    }

    fn check_cmp3(
        &mut self,
        lhs: &Expr,
        rhs: &Expr,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let (lt, rt) = if Self::is_untyped_literal(lhs) && !Self::is_untyped_literal(rhs) {
            let r = self.check_expr(rhs, None)?;
            let l = self.check_expr(lhs, Some(r.ty))?;
            (l, r)
        } else if !Self::is_untyped_literal(lhs) && Self::is_untyped_literal(rhs) {
            let l = self.check_expr(lhs, None)?;
            let r = self.check_expr(rhs, Some(l.ty))?;
            (l, r)
        } else {
            let l = self.check_expr(lhs, None)?;
            let r = self.check_expr(rhs, None)?;
            (l, r)
        };
        self.finish_cmp3(lt, rt, span)
    }

    fn check_cmp3_from_lhs(
        &mut self,
        lt: TypedExpr,
        rhs: &Expr,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let r_hint = if Self::is_untyped_literal(rhs) {
            Some(lt.ty)
        } else {
            None
        };
        let rt = self.check_expr(rhs, r_hint)?;
        self.finish_cmp3(lt, rt, span)
    }

    fn check_method_call(
        &mut self,
        recv_expr: &Expr,
        method: &str,
        explicit_args: &[Expr],
        span: Span,
        is_infix: bool,
    ) -> Result<TypedExpr, CompileError> {
        if method == "cmp" && explicit_args.len() == 1 && Self::is_untyped_literal(recv_expr) {
            return self.check_cmp3(recv_expr, &explicit_args[0], span);
        }
        let recv_is_move = matches!(unwrap_parens(recv_expr).kind, ExprKind::Move(_));
        let recv_typed = if recv_is_move {
            self.check_expr_consume(recv_expr, None)?
        } else {
            self.check_expr(recv_expr, None)?
        };
        if recv_typed.ty == Type::String {
            let builtin = match method {
                "len" => Some((StringOp::Len, Type::I27, None)),
                "cap" => Some((StringOp::Cap, Type::I27, None)),
                "data_addr" => Some((StringOp::DataAddr, Type::I27, None)),
                "is_empty" => Some((StringOp::IsEmpty, Type::Bool, None)),
                "byte_at" => Some((StringOp::ByteAt, Type::I9, Some(Type::I27))),
                "concat" => Some((StringOp::Concat, Type::String, Some(Type::String))),
                "clone" => Some((StringOp::Clone, Type::String, None)),
                _ => None,
            };
            if let Some((op, ty, arg_ty)) = builtin {
                if is_infix || explicit_args.len() != usize::from(arg_ty.is_some()) {
                    return Err(CompileError::new(
                        span,
                        format!("invalid arguments to string.{method}"),
                    ));
                }
                let mut args = vec![recv_typed];
                if let Some(t) = arg_ty {
                    let value = self.check_expr(&explicit_args[0], Some(t))?;
                    args.push(self.coerce_to(value, t, explicit_args[0].span)?);
                }
                return Ok(TypedExpr {
                    kind: TypedExprKind::StringOp { op, args },
                    ty,
                    span,
                });
            }
        }
        if method == "cmp"
            && recv_typed.ty.is_int()
            && explicit_args.len() == 1
            && !self
                .methods
                .contains_key(&(recv_typed.ty, "cmp".to_string()))
            && !self
                .scope
                .visible_ext_methods
                .contains_key(&(recv_typed.ty, "cmp".to_string()))
        {
            return self.check_cmp3_from_lhs(recv_typed, &explicit_args[0], span);
        }
        if let Type::Vec(vid) = recv_typed.ty {
            if let Some(builtin) = self.check_vec_builtin_method(
                recv_typed.clone(),
                vid,
                method,
                explicit_args,
                span,
                is_infix,
            )? {
                return Ok(builtin);
            }
        }
        if matches!(recv_typed.ty, Type::List(_)) {
            if let Some(builtin) = self.check_list_builtin_method(
                recv_typed.clone(),
                recv_is_move,
                method,
                explicit_args,
                span,
                is_infix,
            )? {
                return Ok(builtin);
            }
        }
        if let Type::Ptr(pid) = recv_typed.ty {
            if let Some(builtin) = self.check_ptr_builtin_method(
                recv_typed.clone(),
                pid,
                method,
                explicit_args,
                span,
                is_infix,
            )? {
                return Ok(builtin);
            }
        }

        let sig = if let Some(inherent) = self.methods.get(&(recv_typed.ty, method.to_string())) {
            if inherent.owner_mod != self.scope.mod_id && !inherent.is_pub {
                return Err(CompileError::new(
                    span,
                    format!(
                        "method '{method}' on `{}` is private (requires `pub`)",
                        self.types.type_name(recv_typed.ty)
                    ),
                ));
            }
            if method == "drop"
                && matches!(
                    recv_typed.ty,
                    Type::Struct(sid) if self.types.structs[sid.0].drop_fn.is_some()
                )
            {
                return Err(CompileError::new(
                    span,
                    "explicit call to destructor `drop` is forbidden",
                ));
            }
            inherent.clone()
        } else if let Some(binding) = self
            .scope
            .visible_ext_methods
            .get(&(recv_typed.ty, method.to_string()))
        {
            binding.resolve(span)?
        } else {
            return Err(CompileError::new(
                span,
                format!(
                    "type `{}` has no method '{method}'",
                    self.types.type_name(recv_typed.ty)
                ),
            ));
        };

        if is_infix && sig.params.len() != 2 {
            return Err(CompileError::new(
                span,
                format!(
                    "infix method '{method}' must accept exactly 1 explicit argument (found {})",
                    sig.params.len().saturating_sub(1)
                ),
            ));
        }
        let mut all_args = Vec::with_capacity(1 + explicit_args.len());
        all_args.push(recv_expr);
        for a in explicit_args {
            all_args.push(a);
        }
        self.check_call_with_args(&sig, method, &all_args, Some(recv_typed), span)
    }

    fn check_ptr_builtin_method(
        &mut self,
        recv_typed: TypedExpr,
        pid: crate::types::PtrId,
        method: &str,
        explicit_args: &[Expr],
        span: Span,
        is_infix: bool,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let pdef = self.types.ptrs[pid.0].clone();
        match method {
            "is_null" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`ptr.is_null()` takes 0 arguments"));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::PtrIsNull {
                        ptr: Box::new(recv_typed),
                    },
                    ty: Type::Bool,
                    span,
                }))
            }
            "addr" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`ptr.addr()` takes 0 arguments"));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::PtrAddr {
                        ptr: Box::new(recv_typed),
                    },
                    ty: Type::I27,
                    span,
                }))
            }
            "offset" => {
                if !self.in_unsafe {
                    return Err(CompileError::new(
                        span,
                        "`ptr.offset(...)` requires an `unsafe { ... }` block",
                    ));
                }
                if pdef.nullable {
                    return Err(CompileError::new(
                        span,
                        "cannot call `.offset()` on nullable pointer `ptr<T>?`",
                    ));
                }
                if pdef.elem == Type::Unit {
                    return Err(CompileError::new(
                        span,
                        "cannot compute pointer offset on `ptr<unit>`",
                    ));
                }
                if is_infix || explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        "`ptr.offset(count)` expects 1 integer argument",
                    ));
                }
                let cnt = self.check_expr(&explicit_args[0], Some(Type::I27))?;
                if !cnt.ty.is_int() {
                    return Err(CompileError::new(
                        explicit_args[0].span,
                        format!(
                            "`ptr.offset` expects balanced integer count, found `{}`",
                            self.types.type_name(cnt.ty)
                        ),
                    ));
                }
                let cnt_i27 = self.coerce_to(cnt, Type::I27, explicit_args[0].span)?;
                let stride = self.types.width_trits(pdef.elem);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::PtrOffset {
                        ptr: Box::new(recv_typed),
                        count: Box::new(cnt_i27),
                        elem_width_trits: stride,
                    },
                    ty: Type::Ptr(pid),
                    span,
                }))
            }
            _ => Ok(None),
        }
    }

    fn check_list_builtin_method(
        &mut self,
        recv_typed: TypedExpr,
        recv_is_move: bool,
        method: &str,
        explicit_args: &[Expr],
        span: Span,
        is_infix: bool,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let Type::List(lid) = recv_typed.ty else {
            unreachable!("check_list_builtin_method requires Type::List receiver");
        };
        let ldef = self.types.lists[lid.0].clone();
        let err_struct = Type::Struct(self.types.error_struct);
        let require_var_recv = |this: &Self| -> Result<Option<PlacePath>, CompileError> {
            if recv_is_move {
                return Err(CompileError::new(
                    span,
                    format!("cannot pass `move` to mutable `var self` method `list.{method}`"),
                ));
            }
            this.validate_mutable_lvalue_from_typed(&recv_typed)
        };
        match method {
            "len" | "cap" | "data_addr" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!("`list.{method}()` takes 0 arguments"),
                    ));
                }
                let op = match method {
                    "len" => ListOp::Len,
                    "cap" => ListOp::Cap,
                    _ => ListOp::DataAddr,
                };
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::I27,
                    span,
                }))
            }
            "is_empty" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        "`list.is_empty()` takes 0 arguments",
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::IsEmpty,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::Bool,
                    span,
                }))
            }
            "sum" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`list.sum()` cannot be used inside global initializers",
                    ));
                }
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`list.sum()` takes 0 arguments"));
                }
                if !ldef.elem.is_int() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`list.sum()` requires balanced integer elements, found `{}`",
                            self.types.type_name(recv_typed.ty)
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Sum,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: ldef.elem,
                    span,
                }))
            }
            "push" | "try_push" => {
                let recv_path = require_var_recv(self)?;
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`list.{method}` expects 1 argument (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                let item = self.with_borrow_guard(
                    recv_path.clone(),
                    false,
                    "list push receiver",
                    span,
                    |this| this.check_expr_consume(&explicit_args[0], Some(ldef.elem)),
                )?;
                if self.reachable {
                    if let Some(PlacePath {
                        root: (id, false), ..
                    }) = recv_path
                    {
                        if !self.init.must_live.contains(&id) {
                            return Err(CompileError::new(
                                span,
                                "list receiver was moved while evaluating push argument",
                            ));
                        }
                    }
                }
                let item = self.coerce_to(item, ldef.elem, explicit_args[0].span)?;
                let (op, ret_ty) = if method == "push" {
                    (ListOp::Push, Type::Unit)
                } else {
                    let res_id = self.types.intern_result(Type::Unit, err_struct);
                    (ListOp::TryPush, Type::Enum(res_id))
                };
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op,
                        list_id: lid,
                        args: vec![recv_typed, item],
                    },
                    ty: ret_ty,
                    span,
                }))
            }
            "pop" => {
                require_var_recv(self)?;
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`list.pop()` takes 0 arguments"));
                }
                let res_id = self.types.intern_result(ldef.elem, err_struct);
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Pop,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::Enum(res_id),
                    span,
                }))
            }
            "clear" => {
                require_var_recv(self)?;
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(span, "`list.clear()` takes 0 arguments"));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::ListOp {
                        op: ListOp::Clear,
                        list_id: lid,
                        args: vec![recv_typed],
                    },
                    ty: Type::Unit,
                    span,
                }))
            }
            _ => Ok(None),
        }
    }

    fn check_vec_builtin_method(
        &mut self,
        recv_typed: TypedExpr,
        vid: VecId,
        method: &str,
        explicit_args: &[Expr],
        span: Span,
        is_infix: bool,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let vdef = self.types.vecs[vid.0].clone();
        match method {
            "len" => {
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`vec.len()` takes 0 arguments (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::VecLen {
                        vec: Box::new(recv_typed),
                        len: vdef.len,
                    },
                    ty: Type::I27,
                    span,
                }))
            }
            "sum" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`vec.sum()` cannot be used inside global initializers",
                    ));
                }
                if is_infix || !explicit_args.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`vec.sum()` takes 0 arguments (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                if !vdef.elem.is_int() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`sum()` requires balanced integer vector elements, found `{}`",
                            self.types.type_name(recv_typed.ty)
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::VecSum {
                        vec: Box::new(recv_typed),
                        vec_id: vid,
                    },
                    ty: vdef.elem,
                    span,
                }))
            }
            "dot" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`dot` cannot be used inside global initializers",
                    ));
                }
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`dot` expects 1 vector argument (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                if !vdef.elem.is_int() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`dot` requires balanced integer vectors, found `{}`",
                            self.types.type_name(recv_typed.ty)
                        ),
                    ));
                }
                let rhs = self.check_expr(&explicit_args[0], Some(Type::Vec(vid)))?;
                if rhs.ty != Type::Vec(vid) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`dot` operand type mismatch: expected `{}`, found `{}`",
                            self.types.type_name(Type::Vec(vid)),
                            self.types.type_name(rhs.ty)
                        ),
                    ));
                }
                Ok(Some(TypedExpr {
                    kind: TypedExprKind::VecDot {
                        lhs: Box::new(recv_typed),
                        rhs: Box::new(rhs),
                        vec_id: vid,
                    },
                    ty: vdef.elem,
                    span,
                }))
            }
            "tdot" => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        span,
                        "`tdot` cannot be used inside global initializers",
                    ));
                }
                if explicit_args.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`tdot` expects 1 vector argument (found {})",
                            explicit_args.len()
                        ),
                    ));
                }
                if vdef.elem == Type::Trit {
                    let rhs = self.check_expr(&explicit_args[0], None)?;
                    let Type::Vec(rvid) = rhs.ty else {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "`tdot` requires an integer vector matching length {}, found `{}`",
                                vdef.len,
                                self.types.type_name(rhs.ty)
                            ),
                        ));
                    };
                    let rv = self.types.vecs[rvid.0].clone();
                    if rv.len != vdef.len || !rv.elem.is_int() {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "`tdot` incompatible operands `{}` and `{}`",
                                self.types.type_name(Type::Vec(vid)),
                                self.types.type_name(rhs.ty)
                            ),
                        ));
                    }
                    let (int_vec_id, int_is_lhs, out_ty) = if rv.elem == Type::Trit {
                        (vid, true, Type::Trit)
                    } else {
                        (rvid, false, rv.elem)
                    };
                    Ok(Some(TypedExpr {
                        kind: TypedExprKind::VecTDot {
                            lhs: Box::new(recv_typed),
                            rhs: Box::new(rhs),
                            int_vec_id,
                            int_is_lhs,
                        },
                        ty: out_ty,
                        span,
                    }))
                } else if vdef.elem.is_int() {
                    let trit_vid = self
                        .types
                        .intern_vec_checked(Type::Trit, vdef.len)
                        .map_err(|m| CompileError::new(span, m))?;
                    let expected_trit_ty = Type::Vec(trit_vid);
                    let rhs = self.check_expr(&explicit_args[0], Some(expected_trit_ty))?;
                    if rhs.ty != expected_trit_ty {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "`tdot` with `{}` expects `{}`, found `{}`",
                                self.types.type_name(Type::Vec(vid)),
                                self.types.type_name(expected_trit_ty),
                                self.types.type_name(rhs.ty)
                            ),
                        ));
                    }
                    Ok(Some(TypedExpr {
                        kind: TypedExprKind::VecTDot {
                            lhs: Box::new(recv_typed),
                            rhs: Box::new(rhs),
                            int_vec_id: vid,
                            int_is_lhs: true,
                        },
                        ty: vdef.elem,
                        span,
                    }))
                } else {
                    Err(CompileError::new(
                        span,
                        format!(
                            "`tdot` requires integer and `trit` vectors, found `{}`",
                            self.types.type_name(Type::Vec(vid))
                        ),
                    ))
                }
            }
            _ => Ok(None),
        }
    }

    fn result_constructor(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
    ) -> Result<Option<TypedExpr>, CompileError> {
        let (receiver, member, args): (Option<&Expr>, &str, &[Expr]) = match &expr.kind {
            ExprKind::MemberAccess { target, member } => (Some(target), member, &[]),
            ExprKind::MemberCall {
                target,
                member,
                args,
                generics,
            } if generics.is_empty() => (Some(target), member, args),
            ExprKind::Ident(name) => (None, name, &[]),
            ExprKind::Call {
                callee,
                args,
                generics,
            } if generics.is_empty() => match &callee.kind {
                ExprKind::Ident(name) => (None, name, args),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let idx = match member {
            "Ok" => 0,
            "Err" => 1,
            _ => return Ok(None),
        };
        let ty = match receiver.map(|e| &e.kind) {
            Some(ExprKind::GenericInst { target, generics }) if matches!(&target.kind,ExprKind::Ident(n) if n=="Result") => {
                resolve_type(
                    &TypeRef {
                        is_var_ptr: false,
                        nullable: false,
                        path: vec!["Result".into()],
                        generics: generics.clone(),
                        span: expr.span,
                    },
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.types,
                    true,
                )?
            }
            Some(ExprKind::Ident(n)) if n == "Result" => hint.ok_or_else(|| {
                CompileError::new(expr.span, "Result constructor needs a Result type context")
            })?,
            None if !self.has_value(member) => match hint {
                Some(ty) => ty,
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
        let Type::Enum(eid) = ty else {
            return Ok(None);
        };
        if self.types.result_types(eid).is_none() {
            return Ok(None);
        }
        let fields = self.types.enums[eid.0].variants[idx].fields.clone();
        if args.len() != fields.len() {
            return Err(CompileError::new(
                expr.span,
                format!("{member} expects {} arguments", fields.len()),
            ));
        }
        let mut values = Vec::new();
        for (a, f) in args.iter().zip(fields) {
            let checked = self.check_expr_consume(a, Some(f.ty))?;
            values.push((f.offset_trits, self.coerce_to(checked, f.ty, a.span)?));
        }
        Ok(Some(TypedExpr {
            kind: TypedExprKind::EnumConstruct {
                enum_id: eid,
                variant_idx: idx,
                args: values,
            },
            ty,
            span: expr.span,
        }))
    }

    fn check_expr_ctx_inner(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
        consume: bool,
        check_borrow: bool,
    ) -> Result<TypedExpr, CompileError> {
        if let Some(value) = self.result_constructor(expr, hint)? {
            return Ok(value);
        }
        match &expr.kind {
            ExprKind::Try(inner) => {
                let err = |msg| CompileError::new(expr.span, msg);
                if self.in_global_init {
                    return Err(err("cannot propagate errors in global initializers"));
                }
                let fn_err = match self.return_type {
                    Type::Enum(eid) => self.types.result_types(eid),
                    _ => None,
                }
                .ok_or_else(|| err("error propagation requires a function returning Result"))?
                .1;
                let value = self.check_expr_consume(inner, None)?;
                let Type::Enum(result_enum) = value.ty else {
                    return Err(err("expected Result operand for '?'"));
                };
                let (ok_ty, err_ty) = self
                    .types
                    .result_types(result_enum)
                    .ok_or_else(|| err("expected Result operand for '?'"))?;
                if fn_err != err_ty {
                    return Err(err("error types must match for '?'"));
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::Try {
                        expr: Box::new(value),
                        result_enum,
                        ok_ty,
                        err_ty,
                    },
                    ty: ok_ty,
                    span: expr.span,
                })
            }
            ExprKind::GenericInst { .. } => Err(CompileError::new(
                expr.span,
                "generic type requires a supported member",
            )),

            ExprKind::BoolLit(b) => Ok(TypedExpr {
                kind: TypedExprKind::BoolConst(*b),
                ty: Type::Bool,
                span: expr.span,
            }),
            ExprKind::TritLit {
                raw,
                single_trit: true,
            } => {
                let v = match raw.as_str() {
                    "-" => -1,
                    "0" => 0,
                    "+" => 1,
                    _ => unreachable!(),
                };
                Ok(TypedExpr {
                    kind: TypedExprKind::TritConst(v),
                    ty: Type::Trit,
                    span: expr.span,
                })
            }
            ExprKind::TritLit {
                raw,
                single_trit: false,
            } => {
                let val = parse_bt_digits(raw).ok_or_else(|| {
                    CompileError::new(expr.span, "balanced ternary literal out of range")
                })?;
                let ty = match hint {
                    Some(t) if t.is_int() => t,
                    _ => Type::I27,
                };
                let (lo, hi) = ty.int_bounds().unwrap();
                if !(lo..=hi).contains(&val) {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "literal `0t{raw}` out of range for `{}`",
                            self.types.type_name(ty)
                        ),
                    ));
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::IntConst(val as i64),
                    ty,
                    span: expr.span,
                })
            }
            ExprKind::IntLit(raw) => self.parse_int_with_hint(raw, false, hint, expr.span),
            ExprKind::FloatLit(raw) => self.parse_float_with_hint(raw, false, hint, expr.span),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: inner,
            } if matches!(inner.kind, ExprKind::IntLit(_)) => {
                let ExprKind::IntLit(raw) = &inner.kind else {
                    unreachable!();
                };
                self.parse_int_with_hint(raw, true, hint, expr.span)
            }
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: inner,
            } if matches!(inner.kind, ExprKind::FloatLit(_)) => {
                let ExprKind::FloatLit(raw) = &inner.kind else {
                    unreachable!();
                };
                self.parse_float_with_hint(raw, true, hint, expr.span)
            }
            ExprKind::NullLit => {
                let Some(Type::Ptr(pid)) = hint else {
                    return Err(CompileError::new(
                        expr.span,
                        "`null` requires a nullable pointer type context (e.g. `ptr<T>?`)",
                    ));
                };
                let pdef = self.types.ptr_def(pid);
                if !pdef.nullable {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot assign `null` to non-nullable pointer `{}`",
                            self.types.type_name(Type::Ptr(pid))
                        ),
                    ));
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::NullPtr,
                    ty: Type::Ptr(pid),
                    span: expr.span,
                })
            }
            ExprKind::Ident(name) => {
                if let Some(entry) = self.lookup_local_only(name).cloned() {
                    if !self.init.must.contains(&entry.id) {
                        return Err(CompileError::new(
                            expr.span,
                            format!("variable '{name}' used before definite initialization"),
                        ));
                    }
                    if !self.init.must_live.contains(&entry.id) {
                        return Err(CompileError::new(
                            expr.span,
                            format!("use of moved variable '{name}'"),
                        ));
                    }
                    if check_borrow {
                        self.check_shared_borrow(
                            &PlacePath {
                                root: (entry.id, false),
                                steps: Vec::new(),
                            },
                            expr.span,
                        )?;
                    }
                    if consume && self.types.is_move(entry.ty) {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot implicitly copy non-Copy type `{}`; use `move {name}`",
                                self.types.type_name(entry.ty)
                            ),
                        ));
                    }
                    return Ok(TypedExpr {
                        kind: TypedExprKind::Var {
                            id: entry.id,
                            is_global: false,
                        },
                        ty: entry.ty,
                        span: expr.span,
                    });
                }
                let entry = self.lookup_global(name, expr.span)?.ok_or_else(|| {
                    CompileError::new(expr.span, format!("unknown identifier '{name}'"))
                })?;
                if check_borrow {
                    self.check_shared_borrow(
                        &PlacePath {
                            root: (entry.id, true),
                            steps: Vec::new(),
                        },
                        expr.span,
                    )?;
                }
                if consume && self.types.is_move(entry.ty) {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot move out of global variable '{name}' of non-Copy type `{}`",
                            self.types.type_name(entry.ty)
                        ),
                    ));
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::Var {
                        id: entry.id,
                        is_global: true,
                    },
                    ty: entry.ty,
                    span: expr.span,
                })
            }
            ExprKind::Move(inner) => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        expr.span,
                        "`move` is not allowed in global initializers",
                    ));
                }
                if !consume {
                    return Err(CompileError::new(
                        expr.span,
                        "`move` is only allowed in ownership-transferring positions",
                    ));
                }
                let ExprKind::Ident(name) = &unwrap_parens(inner).kind else {
                    return Err(CompileError::new(
                        inner.span,
                        "can only `move` from an owned local variable or `move` parameter",
                    ));
                };
                let Some(entry) = self.lookup_local_only(name).cloned() else {
                    return Err(CompileError::new(
                        inner.span,
                        format!("cannot `move` global or unknown variable '{name}'"),
                    ));
                };
                if self.locals[entry.id.0].is_param && !entry.is_move_param {
                    return Err(CompileError::new(
                        inner.span,
                        format!("cannot `move` out of borrowed parameter '{name}'"),
                    ));
                }
                self.check_exclusive_borrow(
                    &PlacePath {
                        root: (entry.id, false),
                        steps: Vec::new(),
                    },
                    inner.span,
                    "move",
                )?;
                if !self.init.must.contains(&entry.id) {
                    return Err(CompileError::new(
                        inner.span,
                        format!("variable '{name}' used before definite initialization"),
                    ));
                }
                if !self.init.must_live.contains(&entry.id) {
                    return Err(CompileError::new(
                        inner.span,
                        format!("use of moved variable '{name}'"),
                    ));
                }
                if self.types.is_move(entry.ty) {
                    if self.reachable {
                        self.init.mark_moved(entry.id);
                    }
                    Ok(TypedExpr {
                        kind: TypedExprKind::Move { id: entry.id },
                        ty: entry.ty,
                        span: expr.span,
                    })
                } else {
                    Ok(TypedExpr {
                        kind: TypedExprKind::Var {
                            id: entry.id,
                            is_global: false,
                        },
                        ty: entry.ty,
                        span: expr.span,
                    })
                }
            }
            ExprKind::UnsafeBlock(block) => {
                if self.in_global_init {
                    return Err(CompileError::new(
                        expr.span,
                        "`unsafe` blocks are not allowed in global initializers",
                    ));
                }
                let prev_unsafe = self.in_unsafe;
                self.in_unsafe = true;
                let res = (|| -> Result<(TypedBlock, Option<TypedExpr>, Type), CompileError> {
                    self.local_scopes.push(HashMap::new());
                    self.func_scopes.push(HashMap::new());
                    self.block_owned_stack.push(Vec::new());
                    let mut stmts = Vec::new();
                    let len = block.stmts.len();
                    let (val_opt, ty) = if len == 0 {
                        (None, Type::Unit)
                    } else {
                        for s in &block.stmts[..len - 1] {
                            let cs = self.check_stmt(s)?;
                            stmts.extend(cs);
                        }
                        if let Stmt::Expr { expr: last_e, .. } = &block.stmts[len - 1] {
                            let checked = self.check_expr_ctx(last_e, hint, consume)?;
                            if checked.ty == Type::Unit {
                                stmts.push(TypedStmt::Expr(checked));
                                (None, Type::Unit)
                            } else {
                                let t = checked.ty;
                                (Some(checked), t)
                            }
                        } else {
                            let cs = self.check_stmt(&block.stmts[len - 1])?;
                            stmts.extend(cs);
                            (None, Type::Unit)
                        }
                    };
                    let owned_locals = self.block_owned_stack.pop().unwrap_or_default();
                    self.func_scopes.pop();
                    self.local_scopes.pop();
                    Ok((
                        TypedBlock {
                            owned_locals,
                            stmts,
                        },
                        val_opt,
                        ty,
                    ))
                })();
                self.in_unsafe = prev_unsafe;
                let (tb, val_opt, ty) = res?;
                Ok(TypedExpr {
                    kind: TypedExprKind::UnsafeBlock {
                        block: tb,
                        val: val_opt.map(Box::new),
                    },
                    ty,
                    span: expr.span,
                })
            }
            ExprKind::StructLit { type_path, fields } => {
                let st_ty = resolve_type_path(
                    type_path,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    false,
                    expr.span,
                )?;
                let Type::Struct(sid) = st_ty else {
                    return Err(CompileError::new(
                        expr.span,
                        format!("`{}` is not a struct type", type_path.join(".")),
                    ));
                };
                let sdef = self.types.structs[sid.0].clone();
                if sdef.owner_mod != self.scope.mod_id {
                    if let Some(priv_field) = sdef.fields.iter().find(|f| !f.is_pub) {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot construct struct `{}` directly because field '{}' is private (use a public constructor)",
                                sdef.name, priv_field.name
                            ),
                        ));
                    }
                }
                let mut provided = HashMap::with_capacity(fields.len());
                let mut typed_fields = Vec::with_capacity(fields.len());
                for (fname, fexpr, fspan) in fields {
                    if provided.contains_key(fname.as_str()) {
                        return Err(CompileError::new(
                            *fspan,
                            format!(
                                "duplicate field '{fname}' in '{}' literal",
                                type_path.join(".")
                            ),
                        ));
                    }
                    let Some(fdef) = sdef.fields.iter().find(|f| &f.name == fname) else {
                        return Err(CompileError::new(
                            *fspan,
                            format!("struct '{}' has no field '{fname}'", type_path.join(".")),
                        ));
                    };
                    let checked = self.check_expr_consume(fexpr, Some(fdef.ty))?;
                    let coerced = self.coerce_to(checked, fdef.ty, fexpr.span)?;
                    provided.insert(fname.as_str(), fdef.offset_trits);
                    typed_fields.push((fdef.offset_trits, coerced));
                }
                for fdef in &sdef.fields {
                    if !provided.contains_key(fdef.name.as_str()) {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "missing field '{}' in '{}' literal",
                                fdef.name,
                                type_path.join(".")
                            ),
                        ));
                    }
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::StructLit {
                        struct_id: sid,
                        fields: typed_fields,
                    },
                    ty: Type::Struct(sid),
                    span: expr.span,
                })
            }
            ExprKind::MemberAccess { target, member } => {
                if let Some(tpath) = extract_ast_path(target) {
                    if !self.has_value(&tpath[0]) {
                        if let Ok(Type::Enum(eid)) = resolve_type_path(
                            &tpath,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            false,
                            expr.span,
                        ) {
                            let vdef = self.types.enums[eid.0]
                                .variants
                                .iter()
                                .enumerate()
                                .find(|(_, v)| &v.name == member)
                                .map(|(idx, v)| (idx, v.clone()));
                            let Some((vidx, vdef)) = vdef else {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!("enum '{}' has no variant '{member}'", tpath.join(".")),
                                ));
                            };
                            if !vdef.fields.is_empty() {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!(
                                        "variant '{}.{member}' requires {} argument(s)",
                                        tpath.join("."),
                                        vdef.fields.len()
                                    ),
                                ));
                            }
                            return Ok(TypedExpr {
                                kind: TypedExprKind::EnumConstruct {
                                    enum_id: eid,
                                    variant_idx: vidx,
                                    args: Vec::new(),
                                },
                                ty: Type::Enum(eid),
                                span: expr.span,
                            });
                        }
                        if let Ok(mid) =
                            resolve_module_path(self.scope, self.all_scopes, &tpath, expr.span)
                        {
                            let tscope = &self.all_scopes[mid.0];
                            if let Some(gb) = tscope.export_globals.get(member) {
                                let entry = gb.resolve(expr.span)?;
                                if check_borrow {
                                    self.check_shared_borrow(
                                        &PlacePath {
                                            root: (entry.id, true),
                                            steps: Vec::new(),
                                        },
                                        expr.span,
                                    )?;
                                }
                                if consume && self.types.is_move(entry.ty) {
                                    return Err(CompileError::new(
                                        expr.span,
                                        format!(
                                            "cannot move out of global `{}.{member}`",
                                            tpath.join(".")
                                        ),
                                    ));
                                }
                                return Ok(TypedExpr {
                                    kind: TypedExprKind::Var {
                                        id: entry.id,
                                        is_global: true,
                                    },
                                    ty: entry.ty,
                                    span: expr.span,
                                });
                            }
                            let msg = if tscope.own_globals.contains_key(member) {
                                format!(
                                    "global '{member}' in module '{}' is private (requires `pub`)",
                                    tpath.join(".")
                                )
                            } else {
                                format!(
                                    "module '{}' has no exported value '{member}'",
                                    tpath.join(".")
                                )
                            };
                            return Err(CompileError::new(expr.span, msg));
                        }
                    }
                }
                let base = self.check_expr_base(target, None)?;
                let Type::Struct(sid) = base.ty else {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot access field '{member}' on non-struct type `{}`",
                            self.types.type_name(base.ty)
                        ),
                    ));
                };
                let sdef = &self.types.structs[sid.0];
                let Some((fidx, fdef)) = sdef
                    .fields
                    .iter()
                    .enumerate()
                    .find(|(_, f)| &f.name == member)
                else {
                    return Err(CompileError::new(
                        expr.span,
                        format!("struct `{}` has no field '{member}'", sdef.name),
                    ));
                };
                if sdef.owner_mod != self.scope.mod_id && !fdef.is_pub {
                    return Err(CompileError::new(
                        expr.span,
                        format!("field '{member}' of struct `{}` is private", sdef.name),
                    ));
                }
                if consume && self.types.is_move(fdef.ty) {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot move non-Copy field '{member}' out of struct `{}`",
                            sdef.name
                        ),
                    ));
                }
                let out = TypedExpr {
                    kind: TypedExprKind::FieldAccess {
                        field_idx: fidx,
                        offset_trits: fdef.offset_trits,
                        base: Box::new(base),
                    },
                    ty: fdef.ty,
                    span: expr.span,
                };
                if check_borrow {
                    if let Some(path) = self.extract_path_from_typed_expr(&out) {
                        self.check_shared_borrow(&path, expr.span)?;
                    }
                }
                Ok(out)
            }
            ExprKind::MemberCall {
                target,
                member,
                generics,
                args,
            } => {
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        expr.span,
                        "generic calls are deferred to P3-B",
                    ));
                }
                if let ExprKind::GenericInst {
                    target: gen_target,
                    generics: gen_args,
                } = &target.kind
                {
                    if matches!(&gen_target.kind, ExprKind::Ident(n) if n == "list") {
                        let list_ty = resolve_type(
                            &TypeRef {
                                is_var_ptr: false,
                                nullable: false,
                                path: vec!["list".into()],
                                generics: gen_args.clone(),
                                span: target.span,
                            },
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.types,
                            true,
                        )?;
                        let Type::List(lid) = list_ty else {
                            unreachable!("checked list<T> type")
                        };
                        return match member.as_str() {
                            "new" => {
                                if !args.is_empty() {
                                    return Err(CompileError::new(
                                        expr.span,
                                        "`list<T>.new()` expects 0 arguments",
                                    ));
                                }
                                Ok(TypedExpr {
                                    kind: TypedExprKind::ListOp {
                                        op: ListOp::New,
                                        list_id: lid,
                                        args: Vec::new(),
                                    },
                                    ty: Type::List(lid),
                                    span: expr.span,
                                })
                            }
                            "with_capacity" => {
                                if args.len() != 1 {
                                    return Err(CompileError::new(
                                        expr.span,
                                        "`list<T>.with_capacity(cap)` expects 1 argument",
                                    ));
                                }
                                let cap_checked = self.check_expr(&args[0], Some(Type::I27))?;
                                let cap_i27 =
                                    self.coerce_to(cap_checked, Type::I27, args[0].span)?;
                                let err_ty = Type::Struct(self.types.error_struct);
                                let res_eid = self.types.intern_result(Type::List(lid), err_ty);
                                Ok(TypedExpr {
                                    kind: TypedExprKind::ListOp {
                                        op: ListOp::WithCapacity,
                                        list_id: lid,
                                        args: vec![cap_i27],
                                    },
                                    ty: Type::Enum(res_eid),
                                    span: expr.span,
                                })
                            }
                            _ => Err(CompileError::new(
                                expr.span,
                                format!("`list<T>` has no static constructor '{member}'"),
                            )),
                        };
                    }
                }
                if let Some(tpath) = extract_ast_path(target) {
                    if !self.has_value(&tpath[0]) {
                        if tpath == ["string"] && member == "from_raw_parts" {
                            if !self.in_unsafe || args.len() != 3 {
                                return Err(CompileError::new(expr.span, "string.from_raw_parts requires three i27 arguments inside unsafe"));
                            }
                            let mut parts = Vec::new();
                            for arg in args {
                                let v = self.check_expr(arg, Some(Type::I27))?;
                                parts.push(self.coerce_to(v, Type::I27, arg.span)?);
                            }
                            return Ok(TypedExpr {
                                kind: TypedExprKind::StringOp {
                                    op: StringOp::FromRawParts,
                                    args: parts,
                                },
                                ty: Type::String,
                                span: expr.span,
                            });
                        }

                        if let Ok(recv_ty) = resolve_type_path(
                            &tpath,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            true,
                            expr.span,
                        ) {
                            let tname = tpath.join(".");
                            if let Some(sig) =
                                self.static_methods.get(&(recv_ty, member.clone())).cloned()
                            {
                                if sig.owner_mod != self.scope.mod_id && !sig.is_pub {
                                    return Err(CompileError::new(
                                        expr.span,
                                        format!("associated function `{tname}.{member}` is private (requires `pub`)"),
                                    ));
                                }
                                let arg_refs: Vec<&Expr> = args.iter().collect();
                                return self.check_call_with_args(
                                    &sig,
                                    &format!("{tname}.{member}"),
                                    &arg_refs,
                                    None,
                                    expr.span,
                                );
                            }
                            if let Type::Enum(eid) = recv_ty {
                                let vdef = self.types.enums[eid.0]
                                    .variants
                                    .iter()
                                    .enumerate()
                                    .find(|(_, v)| &v.name == member)
                                    .map(|(idx, v)| (idx, v.clone()));
                                let Some((vidx, vdef)) = vdef else {
                                    return Err(CompileError::new(
                                        expr.span,
                                        format!("enum '{tname}' has no variant '{member}'"),
                                    ));
                                };
                                if args.len() != vdef.fields.len() {
                                    return Err(CompileError::new(
                                        expr.span,
                                        format!(
                                            "variant '{tname}.{member}' expects {} argument(s), found {}",
                                            vdef.fields.len(),
                                            args.len()
                                        ),
                                    ));
                                }
                                let mut typed_args = Vec::with_capacity(args.len());
                                for (a, fdef) in args.iter().zip(&vdef.fields) {
                                    let checked = self.check_expr_consume(a, Some(fdef.ty))?;
                                    let coerced = self.coerce_to(checked, fdef.ty, a.span)?;
                                    typed_args.push((fdef.offset_trits, coerced));
                                }
                                return Ok(TypedExpr {
                                    kind: TypedExprKind::EnumConstruct {
                                        enum_id: eid,
                                        variant_idx: vidx,
                                        args: typed_args,
                                    },
                                    ty: Type::Enum(eid),
                                    span: expr.span,
                                });
                            }
                            return Err(CompileError::new(
                                expr.span,
                                format!("type `{tname}` has no associated function '{member}'"),
                            ));
                        }
                        if let Ok(mid) =
                            resolve_module_path(self.scope, self.all_scopes, &tpath, expr.span)
                        {
                            let tscope = &self.all_scopes[mid.0];
                            if let Some(fb) = tscope.export_funcs.get(member) {
                                let sig = fb.resolve(expr.span)?;
                                let arg_refs: Vec<&Expr> = args.iter().collect();
                                return self.check_call_with_args(
                                    &sig,
                                    &format!("{}.{member}", tpath.join(".")),
                                    &arg_refs,
                                    None,
                                    expr.span,
                                );
                            }
                            let msg = if tscope.own_funcs.contains_key(member) {
                                format!(
                                    "function '{member}' in module '{}' is private (requires `pub`)",
                                    tpath.join(".")
                                )
                            } else {
                                format!(
                                    "module '{}' has no exported function '{member}'",
                                    tpath.join(".")
                                )
                            };
                            return Err(CompileError::new(expr.span, msg));
                        }
                    }
                }
                self.check_method_call(target, member, args, expr.span, false)
            }
            ExprKind::InfixCall { lhs, method, rhs } => self.check_method_call(
                lhs,
                method,
                std::slice::from_ref(rhs.as_ref()),
                expr.span,
                true,
            ),
            ExprKind::Unary { op, expr: inner } => match op {
                UnaryOp::Deref => {
                    if !self.in_unsafe {
                        return Err(CompileError::new(
                            expr.span,
                            "pointer dereference `*ptr` requires an `unsafe { ... }` block",
                        ));
                    }
                    let inner_typed = self.check_expr(inner, None)?;
                    let Type::Ptr(pid) = inner_typed.ty else {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot dereference non-pointer type `{}`",
                                self.types.type_name(inner_typed.ty)
                            ),
                        ));
                    };
                    let pdef = self.types.ptr_def(pid).clone();
                    if pdef.nullable {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot dereference nullable pointer `ptr<T>?` directly",
                        ));
                    }
                    if pdef.elem == Type::Unit {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot dereference `ptr<unit>`",
                        ));
                    }
                    if self.types.is_move(pdef.elem) {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot bitwise-copy non-Copy type `{}` through `*ptr`",
                                self.types.type_name(pdef.elem)
                            ),
                        ));
                    }
                    Ok(TypedExpr {
                        kind: TypedExprKind::Deref {
                            ptr: Box::new(inner_typed),
                        },
                        ty: pdef.elem,
                        span: expr.span,
                    })
                }
                UnaryOp::Neg => {
                    let inner_typed = self.check_expr(inner, hint)?;
                    let ok = inner_typed.ty.is_numeric()
                        || matches!(inner_typed.ty, Type::Vec(vid) if self.types.vecs[vid.0].elem.is_numeric());
                    if !ok {
                        return Err(CompileError::new(
                            expr.span,
                            format!("cannot negate `{}`", self.types.type_name(inner_typed.ty)),
                        ));
                    }
                    let ty = inner_typed.ty;
                    Ok(TypedExpr {
                        kind: TypedExprKind::Unary {
                            op: UnaryOp::Neg,
                            expr: Box::new(inner_typed),
                        },
                        ty,
                        span: expr.span,
                    })
                }
                UnaryOp::NotBool => {
                    let inner_typed = self.check_expr(inner, hint)?;
                    if inner_typed.ty != Type::Bool {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "`!` / `not` requires `bool` (use `~` for `trit`, found `{}`)",
                                self.types.type_name(inner_typed.ty)
                            ),
                        ));
                    }
                    Ok(TypedExpr {
                        kind: TypedExprKind::Unary {
                            op: UnaryOp::NotBool,
                            expr: Box::new(inner_typed),
                        },
                        ty: Type::Bool,
                        span: expr.span,
                    })
                }
                UnaryOp::NotTrit => {
                    let inner_typed = self.check_expr(inner, hint)?;
                    let ok = inner_typed.ty == Type::Trit
                        || matches!(inner_typed.ty, Type::Vec(vid) if self.types.vecs[vid.0].elem == Type::Trit);
                    if !ok {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "`~` requires `trit` or `vec<trit, N>`, found `{}`",
                                self.types.type_name(inner_typed.ty)
                            ),
                        ));
                    }
                    let ty = inner_typed.ty;
                    Ok(TypedExpr {
                        kind: TypedExprKind::Unary {
                            op: UnaryOp::NotTrit,
                            expr: Box::new(inner_typed),
                        },
                        ty,
                        span: expr.span,
                    })
                }
            },
            ExprKind::Binary { op, lhs, rhs } => self.check_binary(*op, lhs, rhs, expr.span),
            ExprKind::Cast {
                kind,
                expr: inner,
                target,
            } => {
                let tgt = resolve_type(
                    target,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.types,
                    true,
                )?;
                let inner_typed = self.check_expr(inner, None)?;
                let from_ty = inner_typed.ty;
                if *kind == CastKind::To
                    && tgt == Type::String
                    && (from_ty.is_int() || from_ty == Type::Bool)
                {
                    return Ok(TypedExpr {
                        kind: TypedExprKind::StringOp {
                            op: StringOp::Format,
                            args: vec![inner_typed],
                        },
                        ty: tgt,
                        span: expr.span,
                    });
                }
                match kind {
                    CastKind::As => {
                        if from_ty == Type::Bool && tgt == Type::Trit {
                            return Err(CompileError::new(
                                expr.span,
                                "`bool as trit` is forbidden; use `b to trit`",
                            ));
                        }
                        let safe_widen = self.types.can_implicit_widen(from_ty, tgt);
                        if !safe_widen {
                            let is_ptr_cast = matches!(from_ty, Type::Ptr(_))
                                && (tgt == Type::I27 || matches!(tgt, Type::Ptr(_)))
                                || (from_ty == Type::I27 && matches!(tgt, Type::Ptr(_)));
                            if is_ptr_cast {
                                if !self.in_unsafe {
                                    return Err(CompileError::new(
                                        expr.span,
                                        format!(
                                            "pointer cast `{} as {}` requires an `unsafe {{ ... }}` block",
                                            self.types.type_name(from_ty),
                                            self.types.type_name(tgt)
                                        ),
                                    ));
                                }
                            } else {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!(
                                        "`as` requires lossless conversion (`{} as {}` changes value or precision; use `to`)",
                                        self.types.type_name(from_ty),
                                        self.types.type_name(tgt)
                                    ),
                                ));
                            }
                        }
                    }
                    CastKind::To => {
                        if from_ty == Type::Trit && tgt == Type::Bool {
                            return Err(CompileError::new(
                                expr.span,
                                "`trit to bool` is forbidden; use `match` to resolve `0t0` explicitly",
                            ));
                        }
                        let valid = (from_ty == Type::Bool && tgt == Type::Trit)
                            || (from_ty.is_numeric() && tgt.is_numeric());
                        if !valid {
                            return Err(CompileError::new(
                                expr.span,
                                format!(
                                    "invalid conversion `{} to {}`",
                                    self.types.type_name(from_ty),
                                    self.types.type_name(tgt)
                                ),
                            ));
                        }
                    }
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::Cast {
                        kind: *kind,
                        expr: Box::new(inner_typed),
                        from_ty,
                    },
                    ty: tgt,
                    span: expr.span,
                })
            }
            ExprKind::Call {
                callee,
                generics,
                args,
            } => {
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        expr.span,
                        "generic calls are deferred to P3-B",
                    ));
                }
                let ExprKind::Ident(name) = &callee.kind else {
                    return Err(CompileError::new(
                        callee.span,
                        "indirect function values are not supported in P3-A",
                    ));
                };
                self.check_call(name, args, hint, expr.span)
            }
            ExprKind::PrefixCall { callee, arg } => {
                self.check_call(callee, std::slice::from_ref(arg.as_ref()), hint, expr.span)
            }
            ExprKind::VecLit(elems) => {
                if elems.is_empty() {
                    let Some(Type::Vec(hvid)) = hint else {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot infer element type for empty vector literal `[]`",
                        ));
                    };
                    let hlen = self.types.vecs[hvid.0].len;
                    if hlen != 0 {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "expected `{}`, found empty vector literal `[]`",
                                self.types.type_name(Type::Vec(hvid))
                            ),
                        ));
                    }
                    return Ok(TypedExpr {
                        kind: TypedExprKind::VecLit {
                            vec_id: hvid,
                            elems: Vec::new(),
                        },
                        ty: Type::Vec(hvid),
                        span: expr.span,
                    });
                }
                let elem_hint = match hint {
                    Some(Type::Vec(hvid)) => Some(self.types.vecs[hvid.0].elem),
                    _ => None,
                };
                let mut checked = Vec::with_capacity(elems.len());
                for e in elems {
                    let ce = self.check_expr_consume(e, elem_hint)?;
                    if ce.ty == Type::Unit {
                        return Err(CompileError::new(
                            e.span,
                            "vector literal elements cannot have type `unit`",
                        ));
                    }
                    checked.push(ce);
                }
                let target_elem = if let Some(eh) = elem_hint {
                    eh
                } else {
                    let mut common = checked[0].ty;
                    for ce in &checked[1..] {
                        common = self.types.unify_branch(common, ce.ty).ok_or_else(|| {
                            CompileError::new(
                                ce.span,
                                format!(
                                    "vector element type `{}` incompatible with `{}`",
                                    self.types.type_name(ce.ty),
                                    self.types.type_name(common)
                                ),
                            )
                        })?;
                    }
                    common
                };
                let mut coerced = Vec::with_capacity(checked.len());
                for (ce, ast_e) in checked.into_iter().zip(elems) {
                    coerced.push(self.coerce_to(ce, target_elem, ast_e.span)?);
                }
                let len = u32::try_from(coerced.len()).map_err(|_| {
                    CompileError::new(expr.span, "vector literal length exceeds u32")
                })?;
                let vid = self
                    .types
                    .intern_vec_checked(target_elem, len)
                    .map_err(|m| CompileError::new(expr.span, m))?;
                Ok(TypedExpr {
                    kind: TypedExprKind::VecLit {
                        vec_id: vid,
                        elems: coerced,
                    },
                    ty: Type::Vec(vid),
                    span: expr.span,
                })
            }
            ExprKind::VecRepeat {
                value,
                len,
                len_span,
            } => {
                let elem_hint = match hint {
                    Some(Type::Vec(hvid)) => Some(self.types.vecs[hvid.0].elem),
                    _ => None,
                };
                let val_checked = self.check_expr_ctx(value, elem_hint, *len == 1)?;
                if val_checked.ty == Type::Unit {
                    return Err(CompileError::new(
                        value.span,
                        "vector element cannot have type `unit`",
                    ));
                }
                let val_final = if let Some(eh) = elem_hint {
                    self.coerce_to(val_checked, eh, value.span)?
                } else {
                    val_checked
                };
                if *len > 1 && self.types.is_move(val_final.ty) {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot repeat non-Copy type `{}` in `[val; {len}]`",
                            self.types.type_name(val_final.ty)
                        ),
                    ));
                }
                let vid = self
                    .types
                    .intern_vec_checked(val_final.ty, *len)
                    .map_err(|m| CompileError::new(*len_span, m))?;
                Ok(TypedExpr {
                    kind: TypedExprKind::VecRepeat {
                        vec_id: vid,
                        value: Box::new(val_final),
                        len: *len,
                    },
                    ty: Type::Vec(vid),
                    span: expr.span,
                })
            }
            ExprKind::Index { target, index } => {
                let tgt = self.check_expr_base(target, None)?;
                let guard_path = if matches!(tgt.ty, Type::List(_)) || self.types.is_move(tgt.ty) {
                    self.extract_path_from_typed_expr(&tgt)
                } else {
                    None
                };
                let idx = self.with_borrow_guard(
                    guard_path,
                    false,
                    "index target",
                    index.span,
                    |this| this.check_expr(index, Some(Type::I27)),
                )?;
                if !idx.ty.is_int() {
                    return Err(CompileError::new(
                        index.span,
                        format!(
                            "index must be a balanced integer, found `{}`",
                            self.types.type_name(idx.ty)
                        ),
                    ));
                }
                let idx_i27 = self.coerce_to(idx, Type::I27, index.span)?;
                let out = match tgt.ty {
                    Type::Vec(vid) => {
                        let vdef = self.types.vecs[vid.0].clone();
                        if consume && self.types.is_move(vdef.elem) {
                            return Err(CompileError::new(
                                expr.span,
                                format!(
                                    "cannot move non-Copy element `{}` out of fixed vector",
                                    self.types.type_name(vdef.elem)
                                ),
                            ));
                        }
                        let const_index = extract_const_vec_index(&idx_i27, vdef.len);
                        TypedExpr {
                            kind: TypedExprKind::Index {
                                target: Box::new(tgt),
                                index: Box::new(idx_i27),
                                len: vdef.len,
                                elem_width_trits: vdef.elem_width_trits,
                                const_index,
                            },
                            ty: vdef.elem,
                            span: expr.span,
                        }
                    }
                    Type::List(lid) => {
                        let ldef = self.types.lists[lid.0].clone();
                        if consume && self.types.is_move(ldef.elem) {
                            return Err(CompileError::new(
                                expr.span,
                                format!(
                                    "cannot move non-Copy element `{}` out of `list`",
                                    self.types.type_name(ldef.elem)
                                ),
                            ));
                        }
                        TypedExpr {
                            kind: TypedExprKind::ListIndex {
                                target: Box::new(tgt),
                                index: Box::new(idx_i27),
                                elem_width_trits: ldef.elem_width_trits,
                            },
                            ty: ldef.elem,
                            span: expr.span,
                        }
                    }
                    _ => {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot index into non-vector/non-list type `{}`",
                                self.types.type_name(tgt.ty)
                            ),
                        ));
                    }
                };
                if check_borrow {
                    if let Some(path) = self.extract_path_from_typed_expr(&out) {
                        self.check_shared_borrow(&path, expr.span)?;
                    }
                }
                Ok(out)
            }
            ExprKind::StringLit(s) => Ok(TypedExpr {
                kind: TypedExprKind::StringLit(s.as_bytes().to_vec()),
                ty: Type::String,
                span: expr.span,
            }),
            ExprKind::IfExpr {
                cond,
                then_block,
                else_block,
            } => {
                let c = self.check_expr(cond, Some(Type::Bool))?;
                if c.ty != Type::Bool {
                    return Err(CompileError::new(
                        cond.span,
                        format!(
                            "`if` condition must be `bool`, found `{}`",
                            self.types.type_name(c.ty)
                        ),
                    ));
                }
                let after_cond_init = self.init.clone();
                let after_cond_reach = self.reachable;
                let (mut tb, then_val) = self.check_value_block_ctx(then_block, hint, consume)?;
                let then_init = self.init.clone();
                let then_reach = self.reachable;

                self.init = after_cond_init;
                self.reachable = after_cond_reach;
                let (mut eb, else_val) = self.check_value_block_ctx(else_block, hint, consume)?;
                let else_init = self.init.clone();
                let else_reach = self.reachable;

                match (then_reach, else_reach) {
                    (true, true) => {
                        self.init = then_init.intersect(&else_init);
                        self.reachable = true;
                    }
                    (true, false) => {
                        self.init = then_init;
                        self.reachable = true;
                    }
                    (false, true) => {
                        self.init = else_init;
                        self.reachable = true;
                    }
                    (false, false) => {
                        self.init = then_init.intersect(&else_init);
                        self.reachable = false;
                    }
                }
                let ty = self
                    .types
                    .unify_branch(then_val.ty, else_val.ty)
                    .ok_or_else(|| {
                        CompileError::new(
                            expr.span,
                            format!(
                                "`if` branch types `{}` and `{}` do not match",
                                self.types.type_name(then_val.ty),
                                self.types.type_name(else_val.ty)
                            ),
                        )
                    })?;
                let tv = self.coerce_to(then_val, ty, tb_span(&mut tb, expr.span))?;
                let ev = self.coerce_to(else_val, ty, tb_span(&mut eb, expr.span))?;
                Ok(TypedExpr {
                    kind: TypedExprKind::IfExpr {
                        cond: Box::new(c),
                        then_block: tb,
                        then_val: Box::new(tv),
                        else_block: eb,
                        else_val: Box::new(ev),
                    },
                    ty,
                    span: expr.span,
                })
            }
            ExprKind::Match(m) => {
                let (scr, consumes_scrutinee, arms, ty_opt) = self.check_match(m, true, hint)?;
                let ty = ty_opt.unwrap();
                Ok(TypedExpr {
                    kind: TypedExprKind::MatchExpr {
                        scrutinee: Box::new(scr),
                        consumes_scrutinee,
                        arms,
                    },
                    ty,
                    span: expr.span,
                })
            }
        }
    }

    fn check_value_block_ctx(
        &mut self,
        block: &Block,
        hint: Option<Type>,
        consume: bool,
    ) -> Result<(TypedBlock, TypedExpr), CompileError> {
        let mut stmts = Vec::new();
        self.local_scopes.push(HashMap::new());
        self.func_scopes.push(HashMap::new());
        self.block_owned_stack.push(Vec::new());
        let len = block.stmts.len();
        if len == 0 {
            self.block_owned_stack.pop();
            self.func_scopes.pop();
            self.local_scopes.pop();
            return Err(CompileError::new(
                block.span,
                "expression block cannot be empty",
            ));
        }
        if self.in_global_init && len > 1 {
            self.block_owned_stack.pop();
            self.func_scopes.pop();
            self.local_scopes.pop();
            return Err(CompileError::new(
                block.span,
                "statements are not allowed inside global initializer expressions",
            ));
        }
        for s in &block.stmts[..len - 1] {
            let cs = match self.check_stmt(s) {
                Ok(c) => c,
                Err(e) => {
                    self.block_owned_stack.pop();
                    self.func_scopes.pop();
                    self.local_scopes.pop();
                    return Err(e);
                }
            };
            stmts.extend(cs);
        }
        let val_expr = match &block.stmts[len - 1] {
            Stmt::Expr { expr, .. } => match self.check_expr_ctx(expr, hint, consume) {
                Ok(v) => v,
                Err(e) => {
                    self.block_owned_stack.pop();
                    self.func_scopes.pop();
                    self.local_scopes.pop();
                    return Err(e);
                }
            },
            other => {
                self.block_owned_stack.pop();
                self.func_scopes.pop();
                self.local_scopes.pop();
                let _ = other;
                return Err(CompileError::new(
                    block.span,
                    "final item of expression block must be an expression",
                ));
            }
        };
        let owned_locals = self.block_owned_stack.pop().unwrap_or_default();
        self.func_scopes.pop();
        self.local_scopes.pop();
        Ok((
            TypedBlock {
                owned_locals,
                stmts,
            },
            val_expr,
        ))
    }

    fn check_call(
        &mut self,
        name: &str,
        args: &[Expr],
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if self.in_global_init {
            return Err(CompileError::new(
                span,
                "function calls are not allowed in global initializers",
            ));
        }
        if let Some(sig) = self.lookup_func(name, span)? {
            let arg_refs: Vec<&Expr> = args.iter().collect();
            return self.check_call_with_args(&sig, name, &arg_refs, None, span);
        }
        if name == "select3" {
            return self.check_select3_builtin(args, hint, span);
        }
        if name == "ptr_of" || name == "var_ptr_of" {
            let is_var = name == "var_ptr_of";
            if !self.in_unsafe {
                return Err(CompileError::new(
                    span,
                    format!("`{name}(...)` requires an `unsafe {{ ... }}` block"),
                ));
            }
            if args.len() != 1 {
                return Err(CompileError::new(
                    span,
                    format!(
                        "`{name}` expects 1 addressable argument, found {}",
                        args.len()
                    ),
                ));
            }
            return self.check_ptr_of_builtin(&args[0], is_var, span);
        }
        Err(CompileError::new(
            span,
            format!("unknown function '{name}'"),
        ))
    }

    fn check_ptr_of_builtin(
        &mut self,
        arg: &Expr,
        is_var: bool,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let mut ast_steps: Vec<AssignStep> = Vec::new();
        let mut cur = arg;
        let base_root = loop {
            let cur_span = cur.span;
            match &cur.kind {
                ExprKind::Ident(base) => break AssignRoot::Ident(base.clone()),
                ExprKind::Unary {
                    op: UnaryOp::Deref,
                    expr: ptr,
                } => break AssignRoot::Deref(ptr.clone()),
                ExprKind::MemberAccess { target, member } => {
                    ast_steps.push(AssignStep::Field(member.clone(), cur_span));
                    cur = target;
                }
                ExprKind::Index { target, index } => {
                    ast_steps.push(AssignStep::Index((**index).clone(), cur_span));
                    cur = target;
                }
                _ => {
                    return Err(CompileError::new(
                        arg.span,
                        "`ptr_of`/`var_ptr_of` argument must be an addressable variable, field, or vector element",
                    ));
                }
            }
        };
        ast_steps.reverse();
        let target = AssignTarget {
            root: base_root,
            steps: ast_steps,
            span: arg.span,
        };
        let (place, path_opt, is_fully_var, label_name) = self.resolve_assign_place(&target)?;
        if let Some(ref p) = path_opt {
            if is_var {
                self.check_exclusive_borrow(p, arg.span, "take `var_ptr_of`")?;
            } else {
                self.check_shared_borrow(p, arg.span)?;
            }
        }
        if let TypedPlaceRoot::Var { id, is_global } = &place.root {
            if !*is_global && !self.init.must_live.contains(id) {
                return Err(CompileError::new(
                    arg.span,
                    format!("variable '{label_name}' used before initialization or after move"),
                ));
            }
        }
        if is_var && !is_fully_var {
            return Err(CompileError::new(
                arg.span,
                "cannot take mutable `var_ptr_of` to immutable `val` variable or field",
            ));
        }
        let pid = self.types.intern_ptr(place.ty, is_var, false);
        Ok(TypedExpr {
            kind: TypedExprKind::PtrOf { place },
            ty: Type::Ptr(pid),
            span,
        })
    }

    fn check_select3_builtin(
        &mut self,
        args: &[Expr],
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if args.len() != 4 {
            return Err(CompileError::new(
                span,
                format!(
                    "`select3` expects 4 arguments (mask, neg, zero, pos), found {}",
                    args.len()
                ),
            ));
        }
        let mask = self.check_expr(&args[0], None)?;
        let Type::Vec(mvid) = mask.ty else {
            return Err(CompileError::new(
                args[0].span,
                format!(
                    "`select3` mask must be `vec<trit, N>`, found `{}`",
                    self.types.type_name(mask.ty)
                ),
            ));
        };
        let mdef = self.types.vecs[mvid.0].clone();
        if mdef.elem != Type::Trit {
            return Err(CompileError::new(
                args[0].span,
                format!(
                    "`select3` mask must have element type `trit`, found `{}`",
                    self.types.type_name(mask.ty)
                ),
            ));
        }
        let cand_hint = match hint {
            Some(Type::Vec(hvid)) if self.types.vecs[hvid.0].len == mdef.len => {
                Some(Type::Vec(hvid))
            }
            _ => None,
        };
        let neg = self.check_expr(&args[1], cand_hint)?;
        let Type::Vec(vid) = neg.ty else {
            return Err(CompileError::new(
                args[1].span,
                format!(
                    "`select3` candidates must be vectors matching length {}, found `{}`",
                    mdef.len,
                    self.types.type_name(neg.ty)
                ),
            ));
        };
        if self.types.vecs[vid.0].len != mdef.len {
            return Err(CompileError::new(
                args[1].span,
                format!(
                    "`select3` length mismatch: mask has length {}, found `{}`",
                    mdef.len,
                    self.types.type_name(neg.ty)
                ),
            ));
        }
        let zero = self.check_expr(&args[2], Some(neg.ty))?;
        let pos = self.check_expr(&args[3], Some(neg.ty))?;
        if zero.ty != neg.ty {
            return Err(CompileError::new(
                args[2].span,
                format!(
                    "`select3` third candidate type mismatch: expected `{}`, found `{}`",
                    self.types.type_name(neg.ty),
                    self.types.type_name(zero.ty)
                ),
            ));
        }
        if pos.ty != neg.ty {
            return Err(CompileError::new(
                args[3].span,
                format!(
                    "`select3` fourth candidate type mismatch: expected `{}`, found `{}`",
                    self.types.type_name(neg.ty),
                    self.types.type_name(pos.ty)
                ),
            ));
        }
        Ok(TypedExpr {
            kind: TypedExprKind::VecSelect3 {
                mask: Box::new(mask),
                neg: Box::new(neg),
                zero: Box::new(zero),
                pos: Box::new(pos),
                vec_id: vid,
            },
            ty: Type::Vec(vid),
            span,
        })
    }

    fn check_binary(
        &mut self,
        op: BinaryOp,
        lhs: &Expr,
        rhs: &Expr,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if matches!(op, BinaryOp::BoolAnd | BinaryOp::BoolOr) {
            let lt = self.check_expr(lhs, Some(Type::Bool))?;
            let after_lhs_init = self.init.clone();
            let after_lhs_reach = self.reachable;
            let rt = self.check_expr(rhs, Some(Type::Bool))?;
            if lt.ty != Type::Bool || rt.ty != Type::Bool {
                return Err(CompileError::new(
                    span,
                    format!(
                        "`and` / `&&` / `or` / `||` require `bool` operands, found `{}` and `{}`",
                        self.types.type_name(lt.ty),
                        self.types.type_name(rt.ty)
                    ),
                ));
            }
            if self.reachable {
                self.init = after_lhs_init.intersect(&self.init);
            } else {
                self.init = after_lhs_init;
            }
            self.reachable = after_lhs_reach;
            return Ok(TypedExpr {
                kind: TypedExprKind::Binary {
                    op,
                    lhs: Box::new(lt),
                    rhs: Box::new(rt),
                },
                ty: Type::Bool,
                span,
            });
        }

        // §4.2: Untyped literal / `null` / vector literal checks peer operand's concrete type first!
        let (lt, rt) = if matches!(lhs.kind, ExprKind::NullLit)
            && !matches!(rhs.kind, ExprKind::NullLit)
        {
            let r = self.check_expr(rhs, None)?;
            let null_hint = match r.ty {
                Type::Ptr(pid) => {
                    let pd = self.types.ptrs[pid.0].clone();
                    Some(Type::Ptr(self.types.intern_ptr(pd.elem, pd.is_var, true)))
                }
                other => Some(other),
            };
            let l = self.check_expr(lhs, null_hint)?;
            (l, r)
        } else if !matches!(lhs.kind, ExprKind::NullLit) && matches!(rhs.kind, ExprKind::NullLit) {
            let l = self.check_expr(lhs, None)?;
            let null_hint = match l.ty {
                Type::Ptr(pid) => {
                    let pd = self.types.ptrs[pid.0].clone();
                    Some(Type::Ptr(self.types.intern_ptr(pd.elem, pd.is_var, true)))
                }
                other => Some(other),
            };
            let r = self.check_expr(rhs, null_hint)?;
            (l, r)
        } else if Self::needs_type_hint(lhs) && !Self::needs_type_hint(rhs) {
            let r = self.check_expr(rhs, None)?;
            let l = self.check_expr(lhs, Some(r.ty))?;
            (l, r)
        } else if !Self::needs_type_hint(lhs) && Self::needs_type_hint(rhs) {
            let l = self.check_expr(lhs, None)?;
            let r = self.check_expr(rhs, Some(l.ty))?;
            (l, r)
        } else {
            let l = self.check_expr(lhs, None)?;
            let r = self.check_expr(rhs, None)?;
            (l, r)
        };

        if lt.ty == Type::String
            && rt.ty == Type::String
            && matches!(op, BinaryOp::Eq | BinaryOp::Ne)
        {
            let op = if op == BinaryOp::Eq {
                StringOp::Eq
            } else {
                StringOp::Ne
            };
            return Ok(TypedExpr {
                kind: TypedExprKind::StringOp {
                    op,
                    args: vec![lt, rt],
                },
                ty: Type::Bool,
                span,
            });
        }
        match op {
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                if let (Type::Vec(lv), Type::Vec(rv)) = (lt.ty, rt.ty) {
                    if lv != rv {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "incompatible vector operand types `{}` and `{}`",
                                self.types.type_name(lt.ty),
                                self.types.type_name(rt.ty)
                            ),
                        ));
                    }
                    let elem = self.types.vecs[lv.0].elem;
                    if !elem.is_numeric() {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "arithmetic operator requires numeric vector elements, found `{}`",
                                self.types.type_name(lt.ty)
                            ),
                        ));
                    }
                    if op == BinaryOp::Mod && elem.is_float() {
                        return Err(CompileError::new(
                            span,
                            "floating-point `%` / `mod` is not supported in Tril v0.1",
                        ));
                    }
                    return Ok(TypedExpr {
                        kind: TypedExprKind::Binary {
                            op,
                            lhs: Box::new(lt),
                            rhs: Box::new(rt),
                        },
                        ty: Type::Vec(lv),
                        span,
                    });
                }
                let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
                    CompileError::new(
                        span,
                        format!(
                            "incompatible operand types `{}` and `{}`",
                            self.types.type_name(lt.ty),
                            self.types.type_name(rt.ty)
                        ),
                    )
                })?;
                if op == BinaryOp::Mod && common.is_float() {
                    return Err(CompileError::new(
                        span,
                        "floating-point `%` / `mod` is not supported in Tril v0.1",
                    ));
                }
                let l = self.coerce_to(lt, common, lhs.span)?;
                let r = self.coerce_to(rt, common, rhs.span)?;
                Ok(TypedExpr {
                    kind: TypedExprKind::Binary {
                        op,
                        lhs: Box::new(l),
                        rhs: Box::new(r),
                    },
                    ty: common,
                    span,
                })
            }
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
                    CompileError::new(
                        span,
                        format!(
                            "cannot order `{}` and `{}`",
                            self.types.type_name(lt.ty),
                            self.types.type_name(rt.ty)
                        ),
                    )
                })?;
                let l = self.coerce_to(lt, common, lhs.span)?;
                let r = self.coerce_to(rt, common, rhs.span)?;
                Ok(TypedExpr {
                    kind: TypedExprKind::Binary {
                        op,
                        lhs: Box::new(l),
                        rhs: Box::new(r),
                    },
                    ty: Type::Bool,
                    span,
                })
            }
            BinaryOp::Eq | BinaryOp::Ne => {
                if lt.ty == Type::Bool && rt.ty == Type::Bool {
                    return Ok(TypedExpr {
                        kind: TypedExprKind::Binary {
                            op,
                            lhs: Box::new(lt),
                            rhs: Box::new(rt),
                        },
                        ty: Type::Bool,
                        span,
                    });
                }
                if let (Type::Ptr(p1), Type::Ptr(p2)) = (lt.ty, rt.ty) {
                    let pd1 = &self.types.ptrs[p1.0];
                    let pd2 = &self.types.ptrs[p2.0];
                    if pd1.elem != pd2.elem {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "cannot compare pointers of different pointee types `{}` and `{}`",
                                self.types.type_name(lt.ty),
                                self.types.type_name(rt.ty)
                            ),
                        ));
                    }
                    return Ok(TypedExpr {
                        kind: TypedExprKind::Binary {
                            op,
                            lhs: Box::new(lt),
                            rhs: Box::new(rt),
                        },
                        ty: Type::Bool,
                        span,
                    });
                }
                if let (Type::Enum(e1), Type::Enum(e2)) = (lt.ty, rt.ty) {
                    if e1 == e2 && self.types.is_unit_only_enum(e1) {
                        return Ok(TypedExpr {
                            kind: TypedExprKind::Binary {
                                op,
                                lhs: Box::new(lt),
                                rhs: Box::new(rt),
                            },
                            ty: Type::Bool,
                            span,
                        });
                    }
                    return Err(CompileError::new(
                        span,
                        format!(
                            "cannot compare `{}` and `{}` with `==`/`is`/`!=`/`is_not` (use `match` for payload enums)",
                            self.types.type_name(lt.ty),
                            self.types.type_name(rt.ty)
                        ),
                    ));
                }
                if (lt.ty == Type::Bool) != (rt.ty == Type::Bool) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`bool` cannot be compared with `{}` (strict `bool != trit` isolation)",
                            if lt.ty == Type::Bool {
                                self.types.type_name(rt.ty)
                            } else {
                                self.types.type_name(lt.ty)
                            }
                        ),
                    ));
                }
                let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
                    CompileError::new(
                        span,
                        format!(
                            "cannot compare `{}` and `{}`",
                            self.types.type_name(lt.ty),
                            self.types.type_name(rt.ty)
                        ),
                    )
                })?;
                let l = self.coerce_to(lt, common, lhs.span)?;
                let r = self.coerce_to(rt, common, rhs.span)?;
                Ok(TypedExpr {
                    kind: TypedExprKind::Binary {
                        op,
                        lhs: Box::new(l),
                        rhs: Box::new(r),
                    },
                    ty: Type::Bool,
                    span,
                })
            }
            BinaryOp::TritAnd | BinaryOp::TritXor | BinaryOp::TritOr => {
                if let (Type::Vec(lv), Type::Vec(rv)) = (lt.ty, rt.ty) {
                    if lv == rv && self.types.vecs[lv.0].elem == Type::Trit {
                        return Ok(TypedExpr {
                            kind: TypedExprKind::Binary {
                                op,
                                lhs: Box::new(lt),
                                rhs: Box::new(rt),
                            },
                            ty: Type::Vec(lv),
                            span,
                        });
                    }
                }
                if lt.ty != Type::Trit || rt.ty != Type::Trit {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`&` / `|` / `xor` / `^` require `trit` or matching `vec<trit, N>` operands, found `{}` and `{}`",
                            self.types.type_name(lt.ty),
                            self.types.type_name(rt.ty)
                        ),
                    ));
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::Binary {
                        op,
                        lhs: Box::new(lt),
                        rhs: Box::new(rt),
                    },
                    ty: Type::Trit,
                    span,
                })
            }
            BinaryOp::BoolAnd | BinaryOp::BoolOr => {
                unreachable!("short-circuit bool operators handled above")
            }
        }
    }

    fn coerce_to(
        &self,
        expr: TypedExpr,
        target: Type,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if expr.ty == target {
            return Ok(expr);
        }
        if self.types.can_implicit_widen(expr.ty, target) {
            let from_ty = expr.ty;
            return Ok(TypedExpr {
                kind: TypedExprKind::Cast {
                    kind: CastKind::As,
                    expr: Box::new(expr),
                    from_ty,
                },
                ty: target,
                span,
            });
        }
        Err(CompileError::new(
            span,
            format!(
                "expected type `{}`, found `{}`",
                self.types.type_name(target),
                self.types.type_name(expr.ty)
            ),
        ))
    }

    fn parse_int_with_hint(
        &self,
        raw: &str,
        negative: bool,
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let ty = match hint {
            Some(t) if t.is_int() => t,
            Some(Type::F27) => {
                let f = parse_decimal_btf(raw, negative, btvm::btf::FloatFormat::Float27)
                    .map_err(|m| CompileError::new(span, m))?;
                return Ok(TypedExpr {
                    kind: TypedExprKind::FloatConst(f),
                    ty: Type::F27,
                    span,
                });
            }
            Some(Type::F54) => {
                let f = parse_decimal_btf(raw, negative, btvm::btf::FloatFormat::Float54)
                    .map_err(|m| CompileError::new(span, m))?;
                return Ok(TypedExpr {
                    kind: TypedExprKind::FloatConst(f),
                    ty: Type::F54,
                    span,
                });
            }
            _ => Type::I27,
        };
        let mag = raw
            .parse::<i128>()
            .map_err(|_| CompileError::new(span, "integer literal exceeds i128"))?;
        let val = if negative { -mag } else { mag };
        let (lo, hi) = ty.int_bounds().unwrap();
        if !(lo..=hi).contains(&val) {
            return Err(CompileError::new(
                span,
                format!(
                    "integer literal {val} out of range for `{}`",
                    self.types.type_name(ty)
                ),
            ));
        }
        if ty == Type::Trit {
            Ok(TypedExpr {
                kind: TypedExprKind::TritConst(val as i8),
                ty: Type::Trit,
                span,
            })
        } else {
            Ok(TypedExpr {
                kind: TypedExprKind::IntConst(val as i64),
                ty,
                span,
            })
        }
    }

    fn parse_float_with_hint(
        &self,
        raw: &str,
        negative: bool,
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let ty = match hint {
            Some(Type::F27) => Type::F27,
            _ => Type::F54,
        };
        let format = ty.float_format().unwrap();
        let val =
            parse_decimal_btf(raw, negative, format).map_err(|m| CompileError::new(span, m))?;
        Ok(TypedExpr {
            kind: TypedExprKind::FloatConst(val),
            ty,
            span,
        })
    }
}

fn extract_const_vec_index(expr: &TypedExpr, len: u32) -> Option<u32> {
    let val = match expr.kind {
        TypedExprKind::IntConst(v) => v,
        TypedExprKind::TritConst(v) => i64::from(v),
        _ => return None,
    };
    if val >= 0 && val < i64::from(len) {
        Some(val as u32)
    } else {
        None
    }
}

fn tb_span(_block: &mut TypedBlock, fallback: Span) -> Span {
    fallback
}

fn parse_bt_digits(raw: &str) -> Option<i128> {
    let mut trits: Vec<i8> = Vec::with_capacity(raw.len());
    // `raw` is MSB-first; `decode_balanced_int` expects low-trit-first.
    for b in raw.bytes().rev() {
        let t = match b {
            b'-' => -1,
            b'0' => 0,
            b'+' => 1,
            _ => return None,
        };
        trits.push(t);
    }
    if trits.len() > 27 {
        return None;
    }
    decode_balanced_int(&trits).ok()
}

fn unwrap_parens(expr: &Expr) -> &Expr {
    expr
}

fn extract_ast_path(expr: &Expr) -> Option<Vec<String>> {
    match &expr.kind {
        ExprKind::Ident(s) => Some(vec![s.clone()]),
        ExprKind::MemberAccess { target, member } => {
            let mut path = extract_ast_path(target)?;
            path.push(member.clone());
            Some(path)
        }
        _ => None,
    }
}

fn stmt_span(stmt: &Stmt) -> Span {
    match stmt {
        Stmt::Binding(b) => b.span,
        Stmt::LocalFunc(f) => f.span,
        Stmt::Assign { span, .. }
        | Stmt::If { span, .. }
        | Stmt::For { span, .. }
        | Stmt::While { span, .. }
        | Stmt::Loop { span, .. }
        | Stmt::Unsafe { span, .. }
        | Stmt::Break(span)
        | Stmt::Continue(span)
        | Stmt::Return { span, .. }
        | Stmt::Expr { span, .. } => *span,
        Stmt::Asm(a) => a.span,
        Stmt::Match(m) => m.span,
    }
}

#[derive(Default)]
struct FuncGlobalSummary {
    direct_reads: HashSet<VarId>,
    direct_writes: HashSet<VarId>,
    direct_callees: HashSet<FuncId>,
    borrow_sites: Vec<(FuncId, VarId, bool, Span)>,
}

fn extract_global_root(expr: &TypedExpr) -> Option<VarId> {
    match &expr.kind {
        TypedExprKind::Var {
            id,
            is_global: true,
        } => Some(*id),
        TypedExprKind::FieldAccess { base, .. }
        | TypedExprKind::Index { target: base, .. }
        | TypedExprKind::ListIndex { target: base, .. } => extract_global_root(base),
        _ => None,
    }
}

fn collect_place_globals(place: &TypedPlace, funcs: &[TypedFunc], out: &mut FuncGlobalSummary) {
    match &place.root {
        TypedPlaceRoot::Var { id, is_global } => {
            if *is_global {
                out.direct_writes.insert(*id);
            }
        }
        TypedPlaceRoot::Deref(ptr) => collect_expr_globals(ptr, funcs, out),
    }
    for step in &place.steps {
        match step {
            TypedPlaceStep::DynamicIndex { index, .. }
            | TypedPlaceStep::ListDynamicIndex { index, .. } => {
                collect_expr_globals(index, funcs, out);
            }
            TypedPlaceStep::StaticOffset(_) => {}
        }
    }
}

fn collect_expr_globals(expr: &TypedExpr, funcs: &[TypedFunc], out: &mut FuncGlobalSummary) {
    match &expr.kind {
        TypedExprKind::IntConst(_)
        | TypedExprKind::TritConst(_)
        | TypedExprKind::BoolConst(_)
        | TypedExprKind::StringLit(_)
        | TypedExprKind::FloatConst(_)
        | TypedExprKind::NullPtr
        | TypedExprKind::Move { .. } => {}
        TypedExprKind::Var { id, is_global } => {
            if *is_global {
                out.direct_reads.insert(*id);
            }
        }
        TypedExprKind::Deref { ptr }
        | TypedExprKind::PtrAddr { ptr }
        | TypedExprKind::PtrIsNull { ptr } => {
            collect_expr_globals(ptr, funcs, out);
        }
        TypedExprKind::PtrOffset { ptr, count, .. } => {
            collect_expr_globals(ptr, funcs, out);
            collect_expr_globals(count, funcs, out);
        }
        TypedExprKind::PtrOf { place } => match &place.root {
            TypedPlaceRoot::Var { id, is_global } => {
                if *is_global {
                    out.direct_reads.insert(*id);
                    out.direct_writes.insert(*id);
                }
            }
            TypedPlaceRoot::Deref(p) => collect_expr_globals(p, funcs, out),
        },
        TypedExprKind::UnsafeBlock { block, val } => {
            collect_block_globals(block, funcs, out);
            if let Some(v) = val {
                collect_expr_globals(v, funcs, out);
            }
        }
        TypedExprKind::Try { expr: base, .. }
        | TypedExprKind::FieldAccess { base, .. }
        | TypedExprKind::Unary { expr: base, .. }
        | TypedExprKind::Cast { expr: base, .. }
        | TypedExprKind::VecRepeat { value: base, .. }
        | TypedExprKind::VecSum { vec: base, .. }
        | TypedExprKind::VecLen { vec: base, .. } => {
            collect_expr_globals(base, funcs, out);
        }
        TypedExprKind::StringOp { args: elems, .. }
        | TypedExprKind::ListOp { args: elems, .. }
        | TypedExprKind::VecLit { elems, .. } => {
            for e in elems {
                collect_expr_globals(e, funcs, out);
            }
        }
        TypedExprKind::Index { target, index, .. }
        | TypedExprKind::ListIndex { target, index, .. } => {
            collect_expr_globals(target, funcs, out);
            collect_expr_globals(index, funcs, out);
        }
        TypedExprKind::StructLit { fields, .. } => {
            for (_, fexpr) in fields {
                collect_expr_globals(fexpr, funcs, out);
            }
        }
        TypedExprKind::EnumConstruct { args, .. } => {
            for (_, aexpr) in args {
                collect_expr_globals(aexpr, funcs, out);
            }
        }
        TypedExprKind::Cmp3 { lhs, rhs }
        | TypedExprKind::Binary { lhs, rhs, .. }
        | TypedExprKind::VecDot { lhs, rhs, .. }
        | TypedExprKind::VecTDot { lhs, rhs, .. } => {
            collect_expr_globals(lhs, funcs, out);
            collect_expr_globals(rhs, funcs, out);
        }
        TypedExprKind::VecSelect3 {
            mask,
            neg,
            zero,
            pos,
            ..
        } => {
            collect_expr_globals(mask, funcs, out);
            collect_expr_globals(neg, funcs, out);
            collect_expr_globals(zero, funcs, out);
            collect_expr_globals(pos, funcs, out);
        }
        TypedExprKind::Call {
            func: callee_id,
            args,
        } => {
            out.direct_callees.insert(*callee_id);
            let callee = &funcs[callee_id.0];
            for (arg, pid) in args.iter().zip(&callee.params) {
                let pvar = &callee.locals[pid.0];
                if let Some(gid) = extract_global_root(arg) {
                    if pvar.is_var {
                        out.direct_reads.insert(gid);
                        out.direct_writes.insert(gid);
                        out.borrow_sites.push((*callee_id, gid, true, arg.span));
                    } else if pvar.ty.is_composite() {
                        out.direct_reads.insert(gid);
                        out.borrow_sites.push((*callee_id, gid, false, arg.span));
                    }
                }
                collect_expr_globals(arg, funcs, out);
            }
        }
        TypedExprKind::IfExpr {
            cond,
            then_block,
            then_val,
            else_block,
            else_val,
        } => {
            collect_expr_globals(cond, funcs, out);
            collect_block_globals(then_block, funcs, out);
            collect_expr_globals(then_val, funcs, out);
            collect_block_globals(else_block, funcs, out);
            collect_expr_globals(else_val, funcs, out);
        }
        TypedExprKind::MatchExpr {
            scrutinee, arms, ..
        } => {
            collect_match_globals(scrutinee, arms, funcs, out);
        }
    }
}

fn collect_match_globals(
    scrutinee: &TypedExpr,
    arms: &[TypedMatchArm],
    funcs: &[TypedFunc],
    out: &mut FuncGlobalSummary,
) {
    collect_expr_globals(scrutinee, funcs, out);
    for arm in arms {
        match &arm.pattern {
            TypedPattern::ConstVar {
                id,
                is_global: true,
                ..
            } => {
                out.direct_reads.insert(*id);
            }
            TypedPattern::Predicate { func: pred_id, .. } => {
                out.direct_callees.insert(*pred_id);
                let pred_fn = &funcs[pred_id.0];
                let param_ty = pred_fn.locals[pred_fn.params[0].0].ty;
                if param_ty.is_composite() {
                    if let Some(gid) = extract_global_root(scrutinee) {
                        out.direct_reads.insert(gid);
                        out.borrow_sites
                            .push((*pred_id, gid, false, scrutinee.span));
                    }
                }
            }
            _ => {}
        }
        collect_block_globals(&arm.body, funcs, out);
        if let Some(res) = &arm.result {
            collect_expr_globals(res, funcs, out);
        }
    }
}

fn collect_block_globals(block: &TypedBlock, funcs: &[TypedFunc], out: &mut FuncGlobalSummary) {
    for stmt in &block.stmts {
        match stmt {
            TypedStmt::Assign { target, value } => {
                collect_place_globals(target, funcs, out);
                collect_expr_globals(value, funcs, out);
            }
            TypedStmt::CompoundAssign { target, value, .. } => {
                if let TypedPlaceRoot::Var {
                    id,
                    is_global: true,
                } = &target.root
                {
                    out.direct_reads.insert(*id);
                }
                collect_place_globals(target, funcs, out);
                collect_expr_globals(value, funcs, out);
            }
            TypedStmt::If {
                cond,
                then_block,
                else_block,
            } => {
                collect_expr_globals(cond, funcs, out);
                collect_block_globals(then_block, funcs, out);
                if let Some(eb) = else_block {
                    collect_block_globals(eb, funcs, out);
                }
            }
            TypedStmt::While { cond, body } => {
                collect_expr_globals(cond, funcs, out);
                collect_block_globals(body, funcs, out);
            }
            TypedStmt::Loop { body } | TypedStmt::Unsafe(body) => {
                collect_block_globals(body, funcs, out);
            }
            TypedStmt::For { iter, body, .. } => {
                collect_expr_globals(iter, funcs, out);
                collect_block_globals(body, funcs, out);
            }
            TypedStmt::Asm { parts } => {
                for p in parts {
                    if let TypedAsmPart::Slot {
                        root,
                        is_global: true,
                        ..
                    } = p
                    {
                        out.direct_reads.insert(*root);
                        out.direct_writes.insert(*root);
                    }
                }
            }
            TypedStmt::Match {
                scrutinee, arms, ..
            } => {
                collect_match_globals(scrutinee, arms, funcs, out);
            }
            TypedStmt::Return { value: Some(v) } | TypedStmt::Expr(v) => {
                collect_expr_globals(v, funcs, out);
            }
            TypedStmt::Break | TypedStmt::Continue | TypedStmt::Return { value: None } => {}
        }
    }
}

/// Rejects global borrows whose callee (directly or transitively) accesses the same global directly,
/// preserving §5.2 exclusive mutable borrow guarantees across global aliasing.
fn verify_global_borrow_exclusivity(
    funcs: &[TypedFunc],
    globals: &[TypedGlobal],
) -> Result<(), CompileError> {
    let n = funcs.len();
    let mut summaries: Vec<FuncGlobalSummary> = Vec::with_capacity(n);
    for f in funcs {
        let mut s = FuncGlobalSummary::default();
        collect_block_globals(&f.body, funcs, &mut s);
        summaries.push(s);
    }

    let mut trans_reads: Vec<HashSet<VarId>> = vec![HashSet::new(); n];
    let mut trans_writes: Vec<HashSet<VarId>> = vec![HashSet::new(); n];
    for root_id in 0..n {
        let mut visited = vec![false; n];
        let mut stack = vec![root_id];
        visited[root_id] = true;
        while let Some(cur) = stack.pop() {
            trans_reads[root_id].extend(&summaries[cur].direct_reads);
            trans_writes[root_id].extend(&summaries[cur].direct_writes);
            for &callee in &summaries[cur].direct_callees {
                if !visited[callee.0] {
                    visited[callee.0] = true;
                    stack.push(callee.0);
                }
            }
        }
    }

    for summary in &summaries {
        for &(callee_id, gid, is_var_borrow, span) in &summary.borrow_sites {
            let gname = &globals[gid.0].name;
            if is_var_borrow {
                if trans_reads[callee_id.0].contains(&gid)
                    || trans_writes[callee_id.0].contains(&gid)
                {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "cannot pass global '{gname}' as mutable `var` borrow while callee accesses '{gname}' directly"
                        ),
                    ));
                }
            } else if trans_writes[callee_id.0].contains(&gid) {
                return Err(CompileError::new(
                    span,
                    format!(
                        "cannot borrow global '{gname}' while callee mutates '{gname}' directly"
                    ),
                ));
            }
        }
    }

    Ok(())
}
