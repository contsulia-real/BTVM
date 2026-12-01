//! Name resolution, multi-module visibility, ownership/move/drop, borrow checking, pointers & asm.

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

mod borrows;
use borrows::{BorrowFacts, ExprBorrows};

mod global_views;
use global_views::{BorrowCall, GlobalViewChecks};

mod impls;
use impls::ImplTable;

use btvm::core::decode_balanced_int;

mod interfaces;
use crate::ast::*;
use crate::btf_lit::parse_decimal_btf;
use crate::diag::CompileError;
use crate::hir::*;
use crate::module::{LoadedGraph, LoadedModule, ModuleId, ResolvedUseKind};
use crate::span::Span;
use crate::types::{
    EnumDef, EnumId, EnumVariantDef, FieldDef, IfaceId, ListId, MonoArg, StructDef, StructId, Type,
    TypeRegistry, VecId,
};
use interfaces::*;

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
    is_variadic: bool,
    return_type: Type,
}

#[derive(Clone, Debug)]
enum ActiveSource {
    Place(PlacePath),
    Returned(BorrowCall),
}

#[derive(Clone, Debug)]
struct ActiveBorrow {
    source: ActiveSource,
    exclusive: bool,
    reason: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PathStep {
    Field(usize),
    ConstIndex(u32),
    DynIndex,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct PlacePath {
    root: (VarId, bool),
    steps: Vec<PathStep>,
}

impl From<(VarId, bool)> for PlacePath {
    fn from(root: (VarId, bool)) -> Self {
        Self {
            root,
            steps: Vec::new(),
        }
    }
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
    borrows: Rc<BorrowFacts>,
    must: HashSet<VarId>,
    may: HashSet<VarId>,
    must_live: HashSet<VarId>,
    may_live: HashSet<VarId>,
}

impl InitState {
    fn with_globals(borrows: Rc<BorrowFacts>) -> Self {
        Self {
            borrows,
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
            borrows: self.join_borrows(other),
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
        Rc::make_mut(&mut self.borrows)
            .var_borrows
            .retain(|path, _| path.root.1 || path.root.0 .0 < limit);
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

const MAX_MONO_DEPTH: usize = 64;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct GenericStructId(usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct GenericEnumId(usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct GenericFuncId(usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct GenericExtId(usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum GenericTypeTemplate {
    Interface(GenericIfaceId),
    Struct(GenericStructId),
    Enum(GenericEnumId),
}

#[derive(Clone, Debug, Default)]
struct SubstEnv {
    types: HashMap<String, Type>,
    consts: HashMap<String, (u32, Type)>,
}

impl SubstEnv {
    fn empty() -> Self {
        Self::default()
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum ExtTargetKey {
    GenericStruct(GenericStructId),
    GenericEnum(GenericEnumId),
    Vec,
    List,
    Result,
    Ptr,
    Concrete(Type),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum FuncMonoKey {
    TopFunc(GenericFuncId, Vec<MonoArg>),
    StructMethod(GenericStructId, usize, Vec<MonoArg>),
    ConcreteStructMethod(StructId, usize, Vec<MonoArg>),
    ExtMethod(GenericExtId, Vec<MonoArg>),
    IfaceMethod(Type, IfaceId, usize, Vec<MonoArg>),
}

#[derive(Clone)]
struct PendingMonoBody<'a> {
    mod_id: ModuleId,
    id: FuncId,
    sig: FuncSig,
    decl: &'a FuncDecl,
    subst: SubstEnv,
    mono_depth: usize,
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

impl SameTarget for GenericTypeTemplate {
    fn same_target(&self, other: &Self) -> bool {
        self == other
    }
}

impl SameTarget for GenericFuncId {
    fn same_target(&self, other: &Self) -> bool {
        self == other
    }
}

impl SameTarget for GenericExtId {
    fn same_target(&self, other: &Self) -> bool {
        self == other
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

fn insert_ext_binding<K: Clone + Eq + std::hash::Hash, T: Clone + SameTarget>(
    map: &mut HashMap<(K, String), Binding<T>>,
    key: (K, String),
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

#[derive(Clone, Default)]
struct ModScope {
    mod_id: usize,
    own_types: HashMap<String, (Type, bool)>,
    own_generic_types: HashMap<String, (GenericTypeTemplate, bool)>,
    own_funcs: HashMap<String, (FuncSig, bool)>,
    own_generic_funcs: HashMap<String, (GenericFuncId, bool)>,
    own_globals: HashMap<String, (VarEntry, bool)>,
    own_ext_methods: HashMap<(Type, String), (FuncSig, bool)>,
    own_generic_exts: HashMap<(ExtTargetKey, String), (GenericExtId, bool)>,
    export_types: HashMap<String, Binding<Type>>,
    export_generic_types: HashMap<String, Binding<GenericTypeTemplate>>,
    export_funcs: HashMap<String, Binding<FuncSig>>,
    export_generic_funcs: HashMap<String, Binding<GenericFuncId>>,
    export_globals: HashMap<String, Binding<VarEntry>>,
    export_ext_methods: HashMap<(Type, String), Binding<FuncSig>>,
    export_generic_exts: HashMap<(ExtTargetKey, String), Binding<GenericExtId>>,
    export_modules: HashMap<String, Binding<ModuleId>>,
    visible_types: HashMap<String, Binding<Type>>,
    visible_generic_types: HashMap<String, Binding<GenericTypeTemplate>>,
    visible_funcs: HashMap<String, Binding<FuncSig>>,
    visible_generic_funcs: HashMap<String, Binding<GenericFuncId>>,
    visible_globals: HashMap<String, Binding<VarEntry>>,
    visible_ext_methods: HashMap<(Type, String), Binding<FuncSig>>,
    visible_generic_exts: HashMap<(ExtTargetKey, String), Binding<GenericExtId>>,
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
    let from = builtin_from();
    let display = builtin_display();
    let mut checker = Checker::new();
    let display_id = checker.new_iface(
        graph.entry_id,
        &display,
        SubstEnv::empty(),
        display.name.clone(),
    );
    debug_assert_eq!(display_id, DISPLAY);
    checker.generic_ifaces.push((graph.entry_id, &from));

    for scope in &mut scopes {
        scope.visible_types.insert(
            "Error".into(),
            Binding::Unique(Type::Struct(checker.types.error_struct)),
        );
    }
    // Pass 0a: Register composite type names & generic type templates per module in topological order,
    // and populate type & submodule imports (`use` / `pub use`).
    let mut struct_decls: Vec<(StructId, ModuleId, &StructDecl)> = Vec::new();
    let mut enum_decls: Vec<(EnumId, ModuleId, &EnumDecl)> = Vec::new();

    for &mid in &graph.topo_order {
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
                            name: decl.name.clone(),
                            fields: Vec::new(),
                            width_trits: 0,
                            drop_fn: None,
                        });
                        checker.pending_layout_structs.push((sid, decl.span));
                        struct_decls.push((sid, mid, decl));
                    } else {
                        validate_generic_params(&decl.generics, &[], mid, &scopes, &mut checker)?;
                        let mut seen_fields = HashSet::new();
                        for f in &decl.fields {
                            if !seen_fields.insert(f.name.as_str()) {
                                return Err(CompileError::new(
                                    f.span,
                                    format!(
                                        "duplicate field '{}' in struct '{}'",
                                        f.name, decl.name
                                    ),
                                ));
                            }
                        }
                        let mut seen_methods = HashSet::new();
                        for m in &decl.methods {
                            if seen_fields.contains(m.name.as_str()) {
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
                                    format!(
                                        "duplicate method '{}' on struct '{}'",
                                        m.name, decl.name
                                    ),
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
                                    &scopes,
                                    &mut checker,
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
                                format!(
                                    "duplicate variant '{}' in enum '{}'",
                                    vdecl.name, decl.name
                                ),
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
                        validate_generic_params(&decl.generics, &[], mid, &scopes, &mut checker)?;
                        for vdecl in &decl.variants {
                            let mut seen_vf = HashSet::new();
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
                            }
                        }
                        let geid = GenericEnumId(checker.generic_enums.len());
                        checker.generic_enums.push((mid, decl));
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
                        insert_binding(
                            &mut my_scope.export_modules,
                            bind_name,
                            imp.target_mod,
                            msg,
                        );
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
                        if let Binding::Unique(ty) = binding {
                            if !my_scope.own_types.contains_key(tname)
                                && !my_scope.own_generic_types.contains_key(tname)
                            {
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
                    for (tname, binding) in &target_scope.export_generic_types {
                        if let Binding::Unique(tpl) = binding {
                            if !my_scope.own_types.contains_key(tname)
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
        if !my_scope.visible_types.contains_key("From") {
            my_scope
                .visible_generic_types
                .entry("From".into())
                .or_insert(Binding::Unique(GenericTypeTemplate::Interface(
                    GenericIfaceId(0),
                )));
        }
        if !my_scope.visible_generic_types.contains_key("Display") {
            my_scope
                .visible_types
                .entry("Display".into())
                .or_insert(Binding::Unique(Type::IfaceView(display_id, false)));
        }
        scopes[mid.0] = my_scope;
    }

    for module in &graph.modules {
        validate_decl_bounds(&module.program, module.id, &scopes, &mut checker)?;
    }
    for index in 0..checker.iface_decls.len() {
        checker.populate_iface(IfaceId(index), &scopes, 0)?;
    }

    // Pass 0b: Resolve field types inside non-generic structs & enums using each defining module's scope.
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
            let fty = resolve_type(
                &f.ty,
                mid,
                &scopes,
                &mut checker,
                &SubstEnv::empty(),
                false,
                0,
            )?;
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
                let fty = resolve_type(
                    &f.ty,
                    mid,
                    &scopes,
                    &mut checker,
                    &SubstEnv::empty(),
                    false,
                    0,
                )?;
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
    checker.finalize_pending_layouts()?;

    for &mid in &graph.topo_order {
        checker.register_impl_declarations(
            mid,
            &graph.modules[mid.0].program.items,
            &struct_decls,
            &enum_decls,
            &scopes,
        )?;
    }

    // Pass 1 (in topological order):
    // Import functions/extensions/globals, register concrete & generic functions/extensions,
    // and check & register globals in dependency order.
    let mut pending_top_funcs: Vec<PendingTopFunc<'_>> = Vec::new();
    let mut pending_methods: Vec<PendingMethod<'_>> = Vec::new();

    for &mid in &graph.topo_order {
        let lmod = &graph.modules[mid.0];

        // 1a. Embedded methods inside non-generic structs declared in `mid`.
        for &(sid, smid, st_decl) in &struct_decls {
            if smid != mid {
                continue;
            }
            checker.concrete_struct_decls.insert(sid, (smid, st_decl));
            let self_ty = Type::Struct(sid);
            for (m_idx, m) in st_decl.methods.iter().enumerate() {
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
                    || checker
                        .concrete_generic_methods
                        .contains_key(&(sid, m.name.clone()))
                {
                    return Err(CompileError::new(
                        m.span,
                        format!("duplicate method '{}' on struct '{}'", m.name, st_decl.name),
                    ));
                }
                if !m.generics.is_empty() {
                    if m.name == "drop" {
                        return Err(CompileError::new(
                            m.span,
                            "destructor `drop` cannot declare method-level generic parameters",
                        ));
                    }
                    validate_generic_params(&m.generics, &[], mid, &scopes, &mut checker)?;
                    checker
                        .concrete_generic_methods
                        .insert((sid, m.name.clone()), m_idx);
                    continue;
                }
                let sig = checker.register_method_sig(
                    mid,
                    &scopes,
                    self_ty,
                    &st_decl.name,
                    m,
                    "__m",
                    &SubstEnv::empty(),
                    0,
                )?;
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

        // 1b. Module top-level functions & extension methods (concrete & generic).
        for item in &lmod.program.items {
            if let TopItem::Func(decl) = item {
                if let Some(recv_tr) = &decl.receiver {
                    if decl.name == "drop" {
                        return Err(CompileError::new(
                            decl.span,
                            "`drop` destructors must be declared directly inside `struct` definitions",
                        ));
                    }
                    if decl.generics.is_empty() {
                        let recv_ty = resolve_type(
                            recv_tr,
                            mid,
                            &scopes,
                            &mut checker,
                            &SubstEnv::empty(),
                            true,
                            0,
                        )?;
                        if recv_ty == Type::Unit {
                            return Err(CompileError::new(
                                decl.span,
                                "cannot define extension method on `unit`",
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
                                        checker.types.type_name(recv_ty)
                                    ),
                                ));
                            }
                            if checker.methods.contains_key(&(recv_ty, decl.name.clone()))
                                || checker
                                    .static_methods
                                    .contains_key(&(recv_ty, decl.name.clone()))
                                || checker
                                    .concrete_generic_methods
                                    .contains_key(&(sid, decl.name.clone()))
                            {
                                return Err(CompileError::new(
                                    decl.span,
                                    format!(
                                        "extension method '{}.{}' conflicts with inherent method on `{}`",
                                        checker.types.type_name(recv_ty),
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
                                    checker.types.type_name(recv_ty),
                                    decl.name
                                ),
                            ));
                        }
                        let recv_disp = sanitize_symbol(&checker.types.type_name(recv_ty));
                        let sig = checker.register_method_sig(
                            mid,
                            &scopes,
                            recv_ty,
                            &recv_disp,
                            decl,
                            "__ext",
                            &SubstEnv::empty(),
                            0,
                        )?;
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
                        validate_generic_params(&decl.generics, &[], mid, &scopes, &mut checker)?;
                        let target_key = classify_ext_target(
                            recv_tr,
                            mid,
                            &scopes,
                            &mut checker,
                            &decl.generics,
                        )?;
                        if let ExtTargetKey::GenericStruct(gsid) = target_key {
                            let st_decl = checker.generic_structs[gsid.0].1;
                            if st_decl.fields.iter().any(|f| f.name == decl.name) {
                                return Err(CompileError::new(
                                    decl.span,
                                    format!(
                                        "extension method '{}' conflicts with field on struct '{}'",
                                        decl.name, st_decl.name
                                    ),
                                ));
                            }
                            if st_decl.methods.iter().any(|m| m.name == decl.name) {
                                return Err(CompileError::new(
                                    decl.span,
                                    format!(
                                        "extension method '{}.{}' conflicts with inherent method",
                                        st_decl.name, decl.name
                                    ),
                                ));
                            }
                        }
                        let key = (target_key, decl.name.clone());
                        if scopes[mid.0].own_generic_exts.contains_key(&key) {
                            return Err(CompileError::new(
                                decl.span,
                                format!("duplicate generic extension method '{}'", decl.name),
                            ));
                        }
                        let gext_id = GenericExtId(checker.generic_exts.len());
                        checker.generic_exts.push((mid, decl));
                        scopes[mid.0]
                            .own_generic_exts
                            .insert(key.clone(), (gext_id, decl.is_pub));
                        scopes[mid.0]
                            .visible_generic_exts
                            .insert(key.clone(), Binding::Unique(gext_id));
                        if decl.is_pub {
                            scopes[mid.0]
                                .export_generic_exts
                                .insert(key, Binding::Unique(gext_id));
                        }
                    }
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
                        || scopes[mid.0].own_generic_types.contains_key(&decl.name)
                        || scopes[mid.0].own_funcs.contains_key(&decl.name)
                        || scopes[mid.0].own_generic_funcs.contains_key(&decl.name)
                        || scopes[mid.0].own_globals.contains_key(&decl.name)
                    {
                        return Err(CompileError::new(
                            decl.span,
                            format!("duplicate top-level symbol '{}'", decl.name),
                        ));
                    }
                    if decl.generics.is_empty() {
                        let mut params = Vec::with_capacity(decl.params.len());
                        for p in &decl.params {
                            if p.name == "self" {
                                return Err(CompileError::new(
                                    p.span,
                                    "`self` parameter is only allowed in struct or extension methods",
                                ));
                            }
                            let ty = resolve_type(
                                &p.ty,
                                mid,
                                &scopes,
                                &mut checker,
                                &SubstEnv::empty(),
                                true,
                                0,
                            )?;
                            params.push((
                                p.mode,
                                p.name.clone(),
                                param_type(&mut checker.types, p, ty),
                            ));
                        }
                        let ret_ty = resolve_type(
                            &decl.return_type,
                            mid,
                            &scopes,
                            &mut checker,
                            &SubstEnv::empty(),
                            true,
                            0,
                        )?;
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
                            is_variadic: decl.params.last().is_some_and(|p| p.is_variadic),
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
                    } else {
                        if decl.name == "main" {
                            return Err(CompileError::new(
                                decl.span,
                                "entrypoint `main` cannot have generic parameters",
                            ));
                        }
                        for p in &decl.params {
                            if p.name == "self" {
                                return Err(CompileError::new(
                                    p.span,
                                    "`self` parameter is only allowed in struct or extension methods",
                                ));
                            }
                        }
                        validate_generic_params(&decl.generics, &[], mid, &scopes, &mut checker)?;
                        let gfid = GenericFuncId(checker.generic_funcs.len());
                        checker.generic_funcs.push((mid, decl));
                        scopes[mid.0]
                            .own_generic_funcs
                            .insert(decl.name.clone(), (gfid, decl.is_pub));
                        scopes[mid.0]
                            .visible_generic_funcs
                            .insert(decl.name.clone(), Binding::Unique(gfid));
                        if decl.is_pub {
                            scopes[mid.0]
                                .export_generic_funcs
                                .insert(decl.name.clone(), Binding::Unique(gfid));
                        }
                    }
                }
            }
        }

        // 1c. Populate imported functions, generic functions, globals, and extension methods.
        let mut my_scope = scopes[mid.0].clone();
        for imp in &lmod.imports {
            let target_scope = &scopes[imp.target_mod.0];
            match &imp.kind {
                ResolvedUseKind::Module { .. } => {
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
                    for ((tkey, mname), binding) in &target_scope.export_generic_exts {
                        if let Binding::Unique(geid) = binding {
                            let msg = format!(
                                "ambiguous generic extension method '{mname}'; imported from multiple modules"
                            );
                            insert_ext_binding(
                                &mut my_scope.visible_generic_exts,
                                (*tkey, mname.clone()),
                                *geid,
                                msg.clone(),
                            );
                            if imp.is_pub {
                                insert_ext_binding(
                                    &mut my_scope.export_generic_exts,
                                    (*tkey, mname.clone()),
                                    *geid,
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
                                && !my_scope.own_generic_funcs.contains_key(fname)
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
                    for (fname, binding) in &target_scope.export_generic_funcs {
                        if let Binding::Unique(gfid) = binding {
                            if !my_scope.own_funcs.contains_key(fname)
                                && !my_scope.own_generic_funcs.contains_key(fname)
                                && !my_scope.own_globals.contains_key(fname)
                            {
                                let msg = format!(
                                    "ambiguous imported generic function '{fname}'; use qualified path or `as` alias"
                                );
                                insert_binding(
                                    &mut my_scope.visible_generic_funcs,
                                    fname.clone(),
                                    *gfid,
                                    msg.clone(),
                                );
                                if imp.is_pub {
                                    insert_binding(
                                        &mut my_scope.export_generic_funcs,
                                        fname.clone(),
                                        *gfid,
                                        msg,
                                    );
                                }
                            }
                        }
                    }
                    for (gname, binding) in &target_scope.export_globals {
                        if let Binding::Unique(entry) = binding {
                            if !my_scope.own_funcs.contains_key(gname)
                                && !my_scope.own_generic_funcs.contains_key(gname)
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
                    for ((tkey, mname), binding) in &target_scope.export_generic_exts {
                        if let Binding::Unique(geid) = binding {
                            let msg = format!(
                                "ambiguous generic extension method '{mname}'; imported from multiple modules"
                            );
                            insert_ext_binding(
                                &mut my_scope.visible_generic_exts,
                                (*tkey, mname.clone()),
                                *geid,
                                msg.clone(),
                            );
                            if imp.is_pub {
                                insert_ext_binding(
                                    &mut my_scope.export_generic_exts,
                                    (*tkey, mname.clone()),
                                    *geid,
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
                    || scopes[mid.0].own_generic_types.contains_key(&bind.name)
                    || scopes[mid.0].own_funcs.contains_key(&bind.name)
                    || scopes[mid.0].own_generic_funcs.contains_key(&bind.name)
                    || scopes[mid.0].own_globals.contains_key(&bind.name)
                {
                    return Err(CompileError::new(
                        bind.span,
                        format!("duplicate top-level symbol '{}'", bind.name),
                    ));
                }
                let ty = match &bind.ty {
                    Some(tr) => {
                        resolve_type(tr, mid, &scopes, &mut checker, &SubstEnv::empty(), true, 0)?
                    }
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
    if entry_scope.own_generic_funcs.contains_key("main") {
        return Err(CompileError::new(
            Span::default(),
            "entrypoint `main` cannot declare generic parameters",
        ));
    }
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

    // Pass 2: Check all concrete methods & top functions module-by-module in topological order,
    // then drain the monomorphization worklist until empty.
    for &mid in &graph.topo_order {
        for pm in pending_methods.iter().filter(|pm| pm.mod_id == mid) {
            checker.check_func_body(
                &scopes[pm.mod_id.0],
                &scopes,
                pm.id,
                &pm.sig,
                pm.decl,
                &[],
                SubstEnv::empty(),
                0,
            )?;
        }
        for pf in pending_top_funcs.iter().filter(|pf| pf.mod_id == mid) {
            checker.check_func_body(
                &scopes[pf.mod_id.0],
                &scopes,
                pf.id,
                &pf.sig,
                pf.decl,
                &[],
                SubstEnv::empty(),
                0,
            )?;
        }
    }
    loop {
        checker.check_pending_impls(&scopes)?;
        let Some(job) = checker.mono_worklist.pop_front() else {
            break;
        };
        checker.check_func_body(
            &scopes[job.mod_id.0],
            &scopes,
            job.id,
            &job.sig,
            job.decl,
            &[],
            job.subst,
            job.mono_depth,
        )?;
    }

    let funcs: Vec<TypedFunc> = checker
        .funcs
        .into_iter()
        .map(|opt| opt.expect("every declared function checked"))
        .collect();

    verify_global_borrow_exclusivity(
        &funcs,
        &checker.globals,
        &checker.types,
        checker.global_view_checks,
    )?;

    Ok(TypedProgram {
        types: checker.types,
        globals: checker.globals,
        funcs,
        main_id: main_sig.id,
    })
}

fn import_type_symbol(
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

fn is_reserved_type_name(name: &str) -> bool {
    Type::from_name(name).is_some()
        || matches!(
            name,
            "Error" | "Result" | "_" | "vec" | "list" | "string" | "ptr" | "self"
        )
}

fn generic_param_name(p: &GenericParam) -> (&str, Span) {
    match p {
        GenericParam::Type { name, span, .. } | GenericParam::Const { name, span, .. } => {
            (name.as_str(), *span)
        }
    }
}

fn validate_generic_params<'ast>(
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

fn sanitize_symbol(name: &str) -> String {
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

fn format_mono_name(base: &str, args: &[MonoArg], types: &TypeRegistry) -> String {
    let parts: Vec<String> = args
        .iter()
        .map(|a| match a {
            MonoArg::Type(t) => types.type_name(*t),
            MonoArg::Const(n) => n.to_string(),
        })
        .collect();
    format!("{base}<{}>", parts.join(", "))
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

fn resolve_generic_type_path(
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

fn classify_ext_target<'ast>(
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

fn resolve_const_param_type<'ast>(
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

fn validate_const_param_value(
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

fn resolve_const_arg(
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
fn resolve_mono_args<'ast>(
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

fn param_type(types: &mut TypeRegistry, param: &Param, ty: Type) -> Type {
    if param.is_variadic {
        Type::Slice(types.intern_slice(ty))
    } else {
        ty
    }
}

fn resolve_type<'ast>(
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

fn try_resolve_type_partial<'ast>(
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

fn build_subst_from_mono<'ast>(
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
fn unify_const_arg<'ast>(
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
fn unify_type_ref<'ast>(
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

#[derive(Clone, Copy, Eq, PartialEq)]
enum VisitState {
    Visiting,
    Done,
}

struct Checker<'ast> {
    iface_decls: Vec<(ModuleId, &'ast InterfaceDecl, SubstEnv)>,
    generic_ifaces: Vec<(ModuleId, &'ast InterfaceDecl)>,
    iface_mono_cache: HashMap<IfaceMonoKey, IfaceId>,
    types: TypeRegistry,
    impls: ImplTable<'ast>,
    global_borrows: Rc<BorrowFacts>,
    global_view_checks: GlobalViewChecks,
    func_clears_var_params: HashMap<FuncId, Vec<bool>>,
    globals: Vec<TypedGlobal>,
    funcs: Vec<Option<TypedFunc>>,
    methods: HashMap<(Type, String), FuncSig>,
    static_methods: HashMap<(Type, String), FuncSig>,
    method_targets: HashMap<FuncId, Type>,
    concrete_struct_decls: HashMap<StructId, (ModuleId, &'ast StructDecl)>,
    concrete_generic_methods: HashMap<(StructId, String), usize>,
    generic_structs: Vec<(ModuleId, &'ast StructDecl)>,
    generic_enums: Vec<(ModuleId, &'ast EnumDecl)>,
    generic_funcs: Vec<(ModuleId, &'ast FuncDecl)>,
    generic_exts: Vec<(ModuleId, &'ast FuncDecl)>,
    struct_mono_cache: HashMap<(GenericStructId, Vec<MonoArg>), StructId>,
    enum_mono_cache: HashMap<(GenericEnumId, Vec<MonoArg>), EnumId>,
    func_mono_cache: HashMap<FuncMonoKey, FuncSig>,
    mono_worklist: VecDeque<PendingMonoBody<'ast>>,
    instantiating_types: usize,
    pending_layout_structs: Vec<(StructId, Span)>,
    pending_layout_enums: Vec<(EnumId, Span)>,
    pending_layout_lists: Vec<(ListId, Span)>,
    pending_layout_vecs: Vec<(VecId, Span)>,
    layout_state: HashMap<(bool, usize), VisitState>,
}

impl<'ast> Checker<'ast> {
    fn new() -> Self {
        Self {
            iface_decls: Vec::new(),
            generic_ifaces: Vec::new(),
            iface_mono_cache: HashMap::new(),
            types: TypeRegistry::new(),
            impls: ImplTable::default(),
            global_borrows: Rc::default(),
            global_view_checks: GlobalViewChecks::default(),
            func_clears_var_params: HashMap::new(),
            globals: Vec::new(),
            funcs: Vec::new(),
            methods: HashMap::new(),
            static_methods: HashMap::new(),
            method_targets: HashMap::new(),
            concrete_struct_decls: HashMap::new(),
            concrete_generic_methods: HashMap::new(),
            generic_structs: Vec::new(),
            generic_enums: Vec::new(),
            generic_funcs: Vec::new(),
            generic_exts: Vec::new(),
            struct_mono_cache: HashMap::new(),
            enum_mono_cache: HashMap::new(),
            func_mono_cache: HashMap::new(),
            mono_worklist: VecDeque::new(),
            instantiating_types: 0,
            pending_layout_structs: Vec::new(),
            pending_layout_enums: Vec::new(),
            pending_layout_lists: Vec::new(),
            pending_layout_vecs: Vec::new(),
            layout_state: HashMap::new(),
        }
    }

    fn finalize_pending_layouts(&mut self) -> Result<(), CompileError> {
        fn visit_type(
            ty: Type,
            span: Span,
            types: &mut TypeRegistry,
            state: &mut HashMap<(bool, usize), VisitState>,
        ) -> Result<u32, CompileError> {
            match ty {
                Type::Struct(cs) => visit((false, cs.0), span, types, state),
                Type::Enum(ce) => visit((true, ce.0), span, types, state),
                Type::Ptr(_) => Ok(27),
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
                    let elem_w = visit_type(elem, span, types, state)?;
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
            key: (bool, usize),
            span: Span,
            types: &mut TypeRegistry,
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
                    let fw = visit_type(fty, span, types, state)?;
                    let fdef = &mut types.structs[sid].fields[fidx];
                    fdef.offset_trits = offset;
                    fdef.width_trits = fw;
                    offset = offset.checked_add(fw).ok_or_else(|| {
                        CompileError::new(span, "struct layout width exceeds u32 capacity")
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
                        let fw = visit_type(fty, span, types, state)?;
                        let fdef = &mut types.enums[eid].variants[vidx].fields[fidx];
                        fdef.offset_trits = payload_base + v_off;
                        fdef.width_trits = fw;
                        v_off = v_off.checked_add(fw).ok_or_else(|| {
                            CompileError::new(
                                span,
                                "enum variant layout width exceeds u32 capacity",
                            )
                        })?;
                    }
                    types.enums[eid].variants[vidx].payload_width_trits = v_off;
                    max_payload = max_payload.max(v_off);
                }
                let total = payload_base.checked_add(max_payload).ok_or_else(|| {
                    CompileError::new(span, "enum layout width exceeds u32 capacity")
                })?;
                types.enums[eid].max_payload_width_trits = max_payload;
                types.enums[eid].width_trits = total;
                state.insert(key, VisitState::Done);
                Ok(total)
            }
        }

        while !self.pending_layout_structs.is_empty()
            || !self.pending_layout_enums.is_empty()
            || !self.pending_layout_vecs.is_empty()
            || !self.pending_layout_lists.is_empty()
        {
            let structs_todo = std::mem::take(&mut self.pending_layout_structs);
            let enums_todo = std::mem::take(&mut self.pending_layout_enums);
            let vecs_todo = std::mem::take(&mut self.pending_layout_vecs);
            let lists_todo = std::mem::take(&mut self.pending_layout_lists);

            for (sid, sp) in structs_todo {
                visit((false, sid.0), sp, &mut self.types, &mut self.layout_state)?;
            }
            for (eid, sp) in enums_todo {
                visit((true, eid.0), sp, &mut self.types, &mut self.layout_state)?;
            }
            for idx in 0..self.types.enums.len() {
                if self.types.result_types(EnumId(idx)).is_some()
                    && !self.layout_state.contains_key(&(true, idx))
                {
                    visit(
                        (true, idx),
                        Span::default(),
                        &mut self.types,
                        &mut self.layout_state,
                    )?;
                }
            }
            for (vid, sp) in vecs_todo {
                visit_type(Type::Vec(vid), sp, &mut self.types, &mut self.layout_state)?;
            }
            for (lid, sp) in lists_todo {
                let elem = self.types.lists[lid.0].elem;
                let width = visit_type(elem, sp, &mut self.types, &mut self.layout_state)?;
                if width == 0 {
                    return Err(CompileError::new(
                        sp,
                        "list element type cannot have zero width",
                    ));
                }
                self.types.lists[lid.0].elem_width_trits = width;
            }
        }
        // An interface signature can intern its variadic slice before the
        // element's struct, enum or vector layout has been populated.
        for i in 0..self.types.slices.len() {
            let elem = self.types.slices[i].elem;
            self.types.slices[i].elem_width_trits = self.types.width_trits(elem);
        }
        Ok(())
    }

    fn instantiate_struct(
        &mut self,
        gsid: GenericStructId,
        args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        finalize_widths: bool,
        span: Span,
    ) -> Result<StructId, CompileError> {
        if let Some(&sid) = self.struct_mono_cache.get(&(gsid, args.clone())) {
            return Ok(sid);
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic type)",
            ));
        }
        let (def_mod, decl) = self.generic_structs[gsid.0];
        let child_subst = build_subst_from_mono(&decl.generics, &args, def_mod, all_scopes, self)?;
        let mono_name = format_mono_name(&decl.name, &args, &self.types);
        let sid = StructId(self.types.structs.len());
        self.types.structs.push(StructDef {
            id: sid,
            owner_mod: def_mod.0,
            is_pub: decl.is_pub,
            name: mono_name,
            fields: Vec::new(),
            width_trits: 0,
            drop_fn: None,
        });
        self.types.set_struct_origin(sid, gsid.0, args.clone());
        self.struct_mono_cache.insert((gsid, args), sid);
        self.instantiating_types += 1;

        let inner_res: Result<(), CompileError> = (|| {
            let mut fdefs = Vec::with_capacity(decl.fields.len());
            for f in &decl.fields {
                let fty = resolve_type(
                    &f.ty,
                    def_mod,
                    all_scopes,
                    self,
                    &child_subst,
                    false,
                    depth + 1,
                )?;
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
            self.types.structs[sid.0].fields = fdefs;
            self.pending_layout_structs.push((sid, decl.span));

            if let Some(m) = decl.methods.iter().find(|m| m.name == "drop") {
                let sig = self.register_method_sig(
                    def_mod,
                    all_scopes,
                    Type::Struct(sid),
                    &sanitize_symbol(&self.types.structs[sid.0].name.clone()),
                    m,
                    "__m",
                    &child_subst,
                    depth + 1,
                )?;
                if m.self_param != Some(SelfParam::Var)
                    || !m.params.is_empty()
                    || sig.return_type != Type::Unit
                {
                    return Err(CompileError::new(
                        m.span,
                        "destructor `drop` must have exact signature `func drop(var self) -> unit`",
                    ));
                }
                self.types.structs[sid.0].drop_fn = Some(sig.id.0);
                self.methods
                    .insert((Type::Struct(sid), "drop".to_string()), sig.clone());
                self.mono_worklist.push_back(PendingMonoBody {
                    mod_id: def_mod,
                    id: sig.id,
                    sig,
                    decl: m,
                    subst: child_subst,
                    mono_depth: depth + 1,
                });
            }
            Ok(())
        })();

        self.instantiating_types -= 1;
        inner_res?;
        if finalize_widths && self.instantiating_types == 0 {
            self.finalize_pending_layouts()?;
        }
        if !decl.implements.is_empty() {
            self.impls.pending_types.push((Type::Struct(sid), span));
        }
        Ok(sid)
    }

    fn instantiate_enum(
        &mut self,
        geid: GenericEnumId,
        args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        finalize_widths: bool,
        span: Span,
    ) -> Result<EnumId, CompileError> {
        if let Some(&eid) = self.enum_mono_cache.get(&(geid, args.clone())) {
            return Ok(eid);
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic type)",
            ));
        }
        let (def_mod, decl) = self.generic_enums[geid.0];
        let child_subst = build_subst_from_mono(&decl.generics, &args, def_mod, all_scopes, self)?;
        let mono_name = format_mono_name(&decl.name, &args, &self.types);
        let (tag_ty, tag_base) =
            TypeRegistry::enum_tag_spec(decl.variants.len()).expect("validated generic enum");
        let tag_w = tag_ty.width_trits();
        let mut vdefs = Vec::with_capacity(decl.variants.len());
        for (vidx, vdecl) in decl.variants.iter().enumerate() {
            vdefs.push(EnumVariantDef {
                name: vdecl.name.clone(),
                tag_value: tag_base + vidx as i64,
                fields: Vec::new(),
                payload_width_trits: 0,
            });
        }
        let eid = EnumId(self.types.enums.len());
        self.types.enums.push(EnumDef {
            id: eid,
            owner_mod: def_mod.0,
            is_pub: decl.is_pub,
            name: mono_name,
            tag_ty,
            payload_offset_trits: tag_w,
            max_payload_width_trits: 0,
            width_trits: tag_w,
            variants: vdefs,
        });
        self.types.set_enum_origin(eid, geid.0, args.clone());
        self.enum_mono_cache.insert((geid, args), eid);
        self.instantiating_types += 1;

        let inner_res: Result<(), CompileError> = (|| {
            for (vidx, vdecl) in decl.variants.iter().enumerate() {
                let mut vfdefs = Vec::with_capacity(vdecl.fields.len());
                for f in &vdecl.fields {
                    let fty = resolve_type(
                        &f.ty,
                        def_mod,
                        all_scopes,
                        self,
                        &child_subst,
                        false,
                        depth + 1,
                    )?;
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
                self.types.enums[eid.0].variants[vidx].fields = vfdefs;
            }
            self.pending_layout_enums.push((eid, decl.span));
            Ok(())
        })();

        self.instantiating_types -= 1;
        inner_res?;
        if finalize_widths && self.instantiating_types == 0 {
            self.finalize_pending_layouts()?;
        }
        if !decl.implements.is_empty() {
            self.impls.pending_types.push((Type::Enum(eid), span));
        }
        Ok(eid)
    }

    fn instantiate_top_func(
        &mut self,
        gfid: GenericFuncId,
        args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let key = FuncMonoKey::TopFunc(gfid, args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic function)",
            ));
        }
        let (def_mod, decl) = self.generic_funcs[gfid.0];
        let subst = build_subst_from_mono(&decl.generics, &args, def_mod, all_scopes, self)?;
        let mut params = Vec::with_capacity(decl.params.len());
        for p in &decl.params {
            let ty = resolve_type(&p.ty, def_mod, all_scopes, self, &subst, true, depth + 1)?;
            params.push((p.mode, p.name.clone(), param_type(&mut self.types, p, ty)));
        }
        let ret_ty = resolve_type(
            &decl.return_type,
            def_mod,
            all_scopes,
            self,
            &subst,
            true,
            depth + 1,
        )?;
        let id = FuncId(self.funcs.len());
        let symbol = format!(
            "m{}__{}__mono_{}",
            def_mod.0,
            sanitize_symbol(&decl.name),
            id.0
        );
        let sig = FuncSig {
            id,
            owner_mod: def_mod.0,
            is_pub: decl.is_pub,
            symbol,
            is_variadic: decl.params.last().is_some_and(|p| p.is_variadic),
            params,
            return_type: ret_ty,
        };
        self.funcs.push(None);
        self.func_mono_cache.insert(key, sig.clone());
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id,
            sig: sig.clone(),
            decl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    #[allow(clippy::too_many_arguments)]
    fn instantiate_struct_method(
        &mut self,
        gsid: GenericStructId,
        method_idx: usize,
        struct_args: &[MonoArg],
        method_args: Vec<MonoArg>,
        recv_sid: StructId,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let mut combined_args = struct_args.to_vec();
        combined_args.extend(method_args);
        let key = FuncMonoKey::StructMethod(gsid, method_idx, combined_args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic method)",
            ));
        }
        let (def_mod, st_decl) = self.generic_structs[gsid.0];
        let mdecl = &st_decl.methods[method_idx];
        let mut all_params = st_decl.generics.clone();
        all_params.extend(mdecl.generics.clone());
        let subst = build_subst_from_mono(&all_params, &combined_args, def_mod, all_scopes, self)?;
        let recv_ty = Type::Struct(recv_sid);
        let recv_disp = sanitize_symbol(&self.types.structs[recv_sid.0].name.clone());
        let sig = self.register_method_sig(
            def_mod,
            all_scopes,
            recv_ty,
            &recv_disp,
            mdecl,
            "__m",
            &subst,
            depth + 1,
        )?;
        self.func_mono_cache.insert(key, sig.clone());
        if mdecl.generics.is_empty() {
            if mdecl.self_param.is_some() {
                self.methods
                    .insert((recv_ty, mdecl.name.clone()), sig.clone());
            } else {
                self.static_methods
                    .insert((recv_ty, mdecl.name.clone()), sig.clone());
            }
        }
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id: sig.id,
            sig: sig.clone(),
            decl: mdecl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    fn instantiate_concrete_struct_method(
        &mut self,
        recv_sid: StructId,
        method_idx: usize,
        method_args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let key = FuncMonoKey::ConcreteStructMethod(recv_sid, method_idx, method_args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic method)",
            ));
        }
        let (def_mod, st_decl) = self.concrete_struct_decls[&recv_sid];
        let mdecl = &st_decl.methods[method_idx];
        let subst =
            build_subst_from_mono(&mdecl.generics, &method_args, def_mod, all_scopes, self)?;
        let recv_ty = Type::Struct(recv_sid);
        let recv_disp = sanitize_symbol(&self.types.structs[recv_sid.0].name.clone());
        let sig = self.register_method_sig(
            def_mod,
            all_scopes,
            recv_ty,
            &recv_disp,
            mdecl,
            "__m",
            &subst,
            depth + 1,
        )?;
        self.func_mono_cache.insert(key, sig.clone());
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id: sig.id,
            sig: sig.clone(),
            decl: mdecl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    fn instantiate_ext_method(
        &mut self,
        geid: GenericExtId,
        args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let key = FuncMonoKey::ExtMethod(geid, args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive extension method)",
            ));
        }
        let (def_mod, decl) = self.generic_exts[geid.0];
        let subst = build_subst_from_mono(&decl.generics, &args, def_mod, all_scopes, self)?;
        let recv_ty = resolve_type(
            decl.receiver.as_ref().expect("extension receiver"),
            def_mod,
            all_scopes,
            self,
            &subst,
            true,
            depth + 1,
        )?;
        let recv_disp = sanitize_symbol(&self.types.type_name(recv_ty));
        let sig = self.register_method_sig(
            def_mod,
            all_scopes,
            recv_ty,
            &recv_disp,
            decl,
            "__ext",
            &subst,
            depth + 1,
        )?;
        self.func_mono_cache.insert(key, sig.clone());
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id: sig.id,
            sig: sig.clone(),
            decl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    #[allow(clippy::too_many_arguments)]
    fn register_method_sig(
        &mut self,
        cur_mod: ModuleId,
        all_scopes: &[ModScope],
        recv_ty: Type,
        recv_name: &str,
        decl: &FuncDecl,
        prefix: &str,
        subst: &SubstEnv,
        depth: usize,
    ) -> Result<FuncSig, CompileError> {
        let mut method_env = subst.clone();
        method_env.types.insert("Self".into(), recv_ty);
        let subst = &method_env;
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
            let ty = resolve_type(&p.ty, cur_mod, all_scopes, self, subst, true, depth)?;
            params.push((p.mode, p.name.clone(), param_type(&mut self.types, p, ty)));
        }
        let ret_ty = resolve_type(
            &decl.return_type,
            cur_mod,
            all_scopes,
            self,
            subst,
            true,
            depth,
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
            is_variadic: decl.params.last().is_some_and(|p| p.is_variadic),
            params,
            return_type: ret_ty,
        };
        self.funcs.push(None);
        self.method_targets.insert(id, recv_ty);
        Ok(sig)
    }

    fn check_global_init(
        &mut self,
        scope: &ModScope,
        all_scopes: &[ModScope],
        expr: &Expr,
        target: Type,
    ) -> Result<TypedExpr, CompileError> {
        let mut fn_ctx = FnChecker {
            init: InitState::with_globals(self.global_borrows.clone()),
            checker: self,
            scope,
            all_scopes,
            local_scopes: vec![HashMap::new()],
            func_scopes: vec![HashMap::new()],
            block_owned_stack: vec![Vec::new()],
            locals: Vec::new(),
            return_type: Type::Unit,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: true,
            in_unsafe: false,
            active_borrows: Vec::new(),
            expr_borrows: Box::default(),
            symbol_prefix: "__global".to_string(),
            subst: SubstEnv::empty(),
            mono_depth: 0,
            local_func_cache: HashMap::new(),
        };
        let checked = fn_ctx.check_expr_ctx(expr, Some(target), true)?;
        let origins = fn_ctx.expr_origins(&checked);
        fn_ctx.validate_escape(&origins, 0, expr.span)?;
        if !origins.is_empty() {
            let id = VarId(fn_ctx.checker.globals.len());
            Rc::make_mut(&mut fn_ctx.checker.global_borrows)
                .var_borrows
                .insert((id, true).into(), origins);
        }
        debug_assert!(fn_ctx.locals.is_empty());
        fn_ctx.coerce_to(checked, target, expr.span)
    }

    #[allow(clippy::too_many_arguments)]
    fn check_func_body(
        &mut self,
        scope: &ModScope,
        all_scopes: &[ModScope],
        id: FuncId,
        sig: &FuncSig,
        decl: &FuncDecl,
        outer_funcs: &[HashMap<String, FuncSig>],
        subst: SubstEnv,
        mono_depth: usize,
    ) -> Result<(), CompileError> {
        let mut subst = subst;
        if let Some(&ty) = self.method_targets.get(&id) {
            subst.types.insert("Self".into(), ty);
        }

        let mut func_scopes = outer_funcs.to_vec();
        func_scopes.push(HashMap::new());
        let mut fn_ctx = FnChecker {
            init: InitState::with_globals(self.global_borrows.clone()),
            checker: self,
            scope,
            all_scopes,
            local_scopes: vec![HashMap::new()],
            func_scopes,
            block_owned_stack: Vec::new(),
            locals: Vec::new(),
            return_type: sig.return_type,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: false,
            in_unsafe: false,
            active_borrows: Vec::new(),
            expr_borrows: Box::default(),
            symbol_prefix: sig.symbol.clone(),
            subst,
            mono_depth,
            local_func_cache: HashMap::new(),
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
            fn_ctx.register_param_borrows(pid, *pty);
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

        fn_ctx.finish_var_param_clears(id);
        fn_ctx.finish_global_returns(id);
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

struct FnChecker<'a, 'ast> {
    checker: &'a mut Checker<'ast>,
    scope: &'a ModScope,
    all_scopes: &'a [ModScope],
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
    expr_borrows: Box<ExprBorrows>,
    symbol_prefix: String,
    subst: SubstEnv,
    mono_depth: usize,
    local_func_cache: HashMap<(usize, usize), FuncId>,
}

impl<'a, 'ast> FnChecker<'a, 'ast> {
    fn check_shared_borrow(&self, path: &PlacePath, span: Span) -> Result<(), CompileError> {
        self.check_live_view_borrows(path, false, span, "read")?;
        self.record_global_access(path, false, span);
        for b in &self.active_borrows {
            if b.exclusive && matches!(&b.source, ActiveSource::Place(p) if paths_overlap(p, path))
            {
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
        self.check_live_view_borrows(path, true, span, action)?;
        self.record_global_access(path, true, span);
        for b in &self.active_borrows {
            if matches!(&b.source, ActiveSource::Place(p) if paths_overlap(p, path)) {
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
                source: ActiveSource::Place(p),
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

    fn lookup_generic_func(
        &self,
        name: &str,
        span: Span,
    ) -> Result<Option<GenericFuncId>, CompileError> {
        match self.scope.visible_generic_funcs.get(name) {
            Some(b) => Ok(Some(b.resolve(span)?)),
            None => Ok(None),
        }
    }

    fn collect_generic_ext_candidates(
        &self,
        recv_ty: Type,
        method: &str,
        span: Span,
    ) -> Result<Vec<GenericExtId>, CompileError> {
        let mut keys = Vec::with_capacity(2);
        keys.push(ExtTargetKey::Concrete(recv_ty));
        match recv_ty {
            Type::Struct(sid) => {
                if let Some((gsid, _)) = self.checker.types.struct_origin(sid) {
                    keys.push(ExtTargetKey::GenericStruct(GenericStructId(gsid)));
                }
            }
            Type::Enum(eid) => {
                if self.checker.types.result_types(eid).is_some() {
                    keys.push(ExtTargetKey::Result);
                }
                if let Some((geid, _)) = self.checker.types.enum_origin(eid) {
                    keys.push(ExtTargetKey::GenericEnum(GenericEnumId(geid)));
                }
            }
            Type::Vec(_) => keys.push(ExtTargetKey::Vec),
            Type::List(_) => keys.push(ExtTargetKey::List),
            Type::Ptr(_) => keys.push(ExtTargetKey::Ptr),
            _ => {}
        }
        let mut out = Vec::new();
        for tk in keys {
            if let Some(binding) = self
                .scope
                .visible_generic_exts
                .get(&(tk, method.to_string()))
            {
                let geid = binding.resolve(span)?;
                if !out.contains(&geid) {
                    out.push(geid);
                }
            }
        }
        Ok(out)
    }

    fn check_enum_variant_ctor(
        &mut self,
        eid: EnumId,
        tname: &str,
        member: &str,
        generics: &[TypeArg],
        args: &[Expr],
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if !generics.is_empty() {
            return Err(CompileError::new(
                span,
                format!(
                    "enum variant `{tname}.{member}` does not take method-level generic parameters"
                ),
            ));
        }
        let vdef = self.checker.types.enums[eid.0]
            .variants
            .iter()
            .enumerate()
            .find(|(_, v)| v.name == member)
            .map(|(idx, v)| (idx, v.clone()));
        let Some((vidx, vdef)) = vdef else {
            return Err(CompileError::new(
                span,
                format!("enum '{tname}' has no variant '{member}'"),
            ));
        };
        if args.len() != vdef.fields.len() {
            return Err(CompileError::new(
                span,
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
            self.hold_expr_borrows(&coerced);
            typed_args.push((fdef.offset_trits, coerced));
        }
        Ok(TypedExpr {
            kind: TypedExprKind::EnumConstruct {
                enum_id: eid,
                variant_idx: vidx,
                args: typed_args,
            },
            ty: Type::Enum(eid),
            span,
        })
    }

    fn validate_move_self_receiver(
        &self,
        recv: &TypedExpr,
        span: Span,
    ) -> Result<(), CompileError> {
        if self.checker.types.is_move(recv.ty)
            && matches!(
                recv.kind,
                TypedExprKind::Var { .. }
                    | TypedExprKind::FieldAccess { .. }
                    | TypedExprKind::Index { .. }
                    | TypedExprKind::SliceIndex { .. }
                    | TypedExprKind::ListIndex { .. }
                    | TypedExprKind::Deref { .. }
            )
        {
            return Err(CompileError::new(
                span,
                format!(
                    "method consumes `move self` of non-Copy type `{}`; write `(move ...)`",
                    self.checker.types.type_name(recv.ty)
                ),
            ));
        }
        Ok(())
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn check_generic_call_inferred<F>(
        &mut self,
        display_name: &str,
        def_mod: ModuleId,
        generic_params: &[GenericParam],
        self_param: Option<(SelfParam, &TypeRef)>,
        params: &[Param],
        return_type: &TypeRef,
        pre_subst: SubstEnv,
        explicit_type_args: &[TypeArg],
        arg_exprs: &[&Expr],
        prechecked_recv: Option<(&Expr, TypedExpr)>,
        hint: Option<Type>,
        span: Span,
        instantiate_fn: F,
    ) -> Result<TypedExpr, CompileError>
    where
        F: FnOnce(&mut Checker<'ast>, Vec<MonoArg>, Span) -> Result<FuncSig, CompileError>,
    {
        if self.in_global_init {
            return Err(CompileError::new(
                span,
                "function calls are not allowed in global initializers",
            ));
        }
        let is_variadic = params.last().is_some_and(|p| p.is_variadic);
        let fixed = params.len() - usize::from(is_variadic);
        if arg_exprs.len() < fixed || (!is_variadic && arg_exprs.len() != fixed) {
            return Err(CompileError::new(
                span,
                format!(
                    "callable '{display_name}' expects {} arguments, found {}",
                    params.len(),
                    arg_exprs.len()
                ),
            ));
        }

        if !explicit_type_args.is_empty() || generic_params.is_empty() {
            let mono_args = if explicit_type_args.is_empty() {
                Vec::new()
            } else {
                resolve_mono_args(
                    generic_params,
                    def_mod,
                    explicit_type_args,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
                    span,
                )?
            };
            let sig = instantiate_fn(self.checker, mono_args, span)?;
            let mut all_args =
                Vec::with_capacity(arg_exprs.len() + usize::from(prechecked_recv.is_some()));
            if let Some((re, _)) = prechecked_recv {
                all_args.push(re);
            }
            all_args.extend_from_slice(arg_exprs);
            return self.check_call_with_args(
                &sig,
                display_name,
                &all_args,
                prechecked_recv.map(|(_, rt)| rt),
                span,
            );
        }

        let mut infer_subst = pre_subst.clone();
        let mut expandable: HashSet<String> = HashSet::new();
        if let (Some((sp, recv_tr)), Some((_, ref recv_typed))) = (self_param, &prechecked_recv) {
            unify_type_ref(
                recv_tr,
                recv_typed.ty,
                def_mod,
                self.all_scopes,
                generic_params,
                &mut infer_subst,
                &mut expandable,
                self.checker,
                sp != SelfParam::Var,
                recv_typed.span,
            )?;
        }

        let hint_subst_opt = if let Some(h) = hint {
            let mut trial = infer_subst.clone();
            let mut trial_exp = HashSet::new();
            let _ = unify_type_ref(
                return_type,
                h,
                def_mod,
                self.all_scopes,
                generic_params,
                &mut trial,
                &mut trial_exp,
                self.checker,
                false,
                span,
            );
            Some(trial)
        } else {
            None
        };

        let mut arg_paths: Vec<(usize, bool, PlacePath)> = Vec::new();
        let saved_borrows = self.active_borrows.len();
        let mut recv_checked_opt: Option<TypedExpr> = None;
        let mut checked_explicit: Vec<TypedExpr> = Vec::with_capacity(arg_exprs.len());
        let arg_offset = usize::from(prechecked_recv.is_some());
        let mut packed = None;

        let args_res: Result<(), CompileError> = (|| {
            if let (Some((sp, _)), Some((recv_ast, recv_typed))) = (self_param, prechecked_recv) {
                match sp {
                    SelfParam::Var => {
                        let p_opt = self.validate_mutable_lvalue_from_typed(&recv_typed)?;
                        if let Some(path) = p_opt {
                            arg_paths.push((0, true, path.clone()));
                            self.active_borrows.push(ActiveBorrow {
                                source: ActiveSource::Place(path),
                                exclusive: false,
                                reason: "mutable call argument",
                            });
                        }
                    }
                    SelfParam::Move => {
                        self.validate_move_self_receiver(&recv_typed, recv_ast.span)?;
                        if let TypedExprKind::Move { id } = recv_typed.kind {
                            arg_paths.push((
                                0,
                                true,
                                PlacePath {
                                    root: (id, false),
                                    steps: Vec::new(),
                                },
                            ));
                        }
                    }
                    SelfParam::Val => {
                        if matches!(unwrap_parens(recv_ast).kind, ExprKind::Move(_)) {
                            return Err(CompileError::new(
                                recv_ast.span,
                                "cannot pass `move` to borrowed `self` parameter",
                            ));
                        }
                        if let Some(path) = self.extract_path_from_typed_expr(&recv_typed) {
                            if self.checker.types.is_move(recv_typed.ty) {
                                self.active_borrows.push(ActiveBorrow {
                                    source: ActiveSource::Place(path.clone()),
                                    exclusive: false,
                                    reason: "borrowed call argument",
                                });
                            }
                            arg_paths.push((0, false, path));
                        }
                    }
                }
                self.hold_expr_borrows(&recv_typed);
                recv_checked_opt = Some(recv_typed);
            }

            for (idx, (p, arg)) in params[..fixed].iter().zip(arg_exprs).enumerate() {
                let p_hint = try_resolve_type_partial(
                    &p.ty,
                    def_mod,
                    self.all_scopes,
                    self.checker,
                    &infer_subst,
                )
                .or_else(|| {
                    hint_subst_opt.as_ref().and_then(|hs| {
                        try_resolve_type_partial(&p.ty, def_mod, self.all_scopes, self.checker, hs)
                    })
                });
                match p.mode {
                    ParamMode::Var => {
                        let (path_opt, typed) = self.check_mutable_lvalue_arg(arg)?;
                        unify_type_ref(
                            &p.ty,
                            typed.ty,
                            def_mod,
                            self.all_scopes,
                            generic_params,
                            &mut infer_subst,
                            &mut expandable,
                            self.checker,
                            false,
                            arg.span,
                        )?;
                        if let Some(path) = path_opt {
                            arg_paths.push((idx + arg_offset, true, path.clone()));
                            self.active_borrows.push(ActiveBorrow {
                                source: ActiveSource::Place(path),
                                exclusive: false,
                                reason: "mutable call argument",
                            });
                        }
                        self.hold_expr_borrows(&typed);
                        checked_explicit.push(typed);
                    }
                    ParamMode::Move => {
                        let checked = self.check_expr_consume(arg, p_hint)?;
                        unify_type_ref(
                            &p.ty,
                            checked.ty,
                            def_mod,
                            self.all_scopes,
                            generic_params,
                            &mut infer_subst,
                            &mut expandable,
                            self.checker,
                            true,
                            arg.span,
                        )?;
                        if let TypedExprKind::Move { id } = checked.kind {
                            arg_paths.push((
                                idx + arg_offset,
                                true,
                                PlacePath {
                                    root: (id, false),
                                    steps: Vec::new(),
                                },
                            ));
                        }
                        self.hold_expr_borrows(&checked);
                        checked_explicit.push(checked);
                    }
                    ParamMode::Val => {
                        let checked = self.check_expr(arg, p_hint)?;
                        unify_type_ref(
                            &p.ty,
                            checked.ty,
                            def_mod,
                            self.all_scopes,
                            generic_params,
                            &mut infer_subst,
                            &mut expandable,
                            self.checker,
                            true,
                            arg.span,
                        )?;
                        if let Some(path) = self.extract_path_from_typed_expr(&checked) {
                            if self.checker.types.is_move(checked.ty) {
                                self.active_borrows.push(ActiveBorrow {
                                    source: ActiveSource::Place(path.clone()),
                                    exclusive: false,
                                    reason: "borrowed call argument",
                                });
                            }
                            arg_paths.push((idx + arg_offset, false, path));
                        }
                        self.hold_expr_borrows(&checked);
                        checked_explicit.push(checked);
                    }
                }
            }
            if is_variadic {
                let param = &params[fixed];
                let tail = &arg_exprs[fixed..];
                let exclusive = arg_paths
                    .iter()
                    .filter(|p| p.1)
                    .map(|p| &p.2)
                    .collect::<Vec<_>>();
                let resolve_tail_hint = |checker: &mut Checker<'ast>, subst: &SubstEnv| {
                    try_resolve_type_partial(&param.ty, def_mod, self.all_scopes, checker, subst)
                        .or_else(|| {
                            hint_subst_opt.as_ref().and_then(|hs| {
                                try_resolve_type_partial(
                                    &param.ty,
                                    def_mod,
                                    self.all_scopes,
                                    checker,
                                    hs,
                                )
                            })
                        })
                };
                if tail.is_empty() {
                    let elem = resolve_tail_hint(self.checker, &infer_subst).ok_or_else(|| {
                        CompileError::new(
                            span,
                            "cannot infer variadic element type from empty argument list",
                        )
                    })?;
                    let sid = self.checker.types.intern_slice(elem);
                    packed = Some(self.check_variadic_args(sid, tail, None, &exclusive, span)?);
                } else if matches!(tail, [arg] if matches!(&arg.kind, ExprKind::Spread(_))) {
                    let arg = tail[0];
                    let ExprKind::Spread(inner) = &arg.kind else {
                        unreachable!();
                    };
                    let value = self.check_expr(inner, None)?;
                    let actual = self.spread_element(&value)?;
                    unify_type_ref(
                        &param.ty,
                        actual,
                        def_mod,
                        self.all_scopes,
                        generic_params,
                        &mut infer_subst,
                        &mut expandable,
                        self.checker,
                        false,
                        arg.span,
                    )?;
                    let elem = resolve_type(
                        &param.ty,
                        def_mod,
                        self.all_scopes,
                        self.checker,
                        &infer_subst,
                        true,
                        self.mono_depth,
                    )?;
                    let sid = self.checker.types.intern_slice(elem);
                    packed =
                        Some(self.check_variadic_args(sid, tail, Some(value), &exclusive, span)?);
                } else {
                    let mut checked_tail = Vec::with_capacity(tail.len());
                    for arg in tail {
                        if matches!(arg.kind, ExprKind::Spread(_)) {
                            return Err(CompileError::new(
                                arg.span,
                                "spread cannot be mixed with other variadic arguments",
                            ));
                        }
                        let arg_hint = resolve_tail_hint(self.checker, &infer_subst);
                        let value = self.check_expr(arg, arg_hint)?;
                        unify_type_ref(
                            &param.ty,
                            value.ty,
                            def_mod,
                            self.all_scopes,
                            generic_params,
                            &mut infer_subst,
                            &mut expandable,
                            self.checker,
                            true,
                            arg.span,
                        )?;
                        if self.checker.types.is_move(value.ty)
                            || matches!(value.ty, Type::IfaceView(..))
                        {
                            self.borrow_variadic_place(&value, &exclusive)?;
                        }
                        self.hold_expr_borrows(&value);
                        checked_tail.push(value);
                    }
                    let elem = resolve_type(
                        &param.ty,
                        def_mod,
                        self.all_scopes,
                        self.checker,
                        &infer_subst,
                        true,
                        self.mono_depth,
                    )?;
                    let sid = self.checker.types.intern_slice(elem);
                    let mut elems = Vec::with_capacity(checked_tail.len());
                    let elem_needs_borrow =
                        self.checker.types.is_move(elem) || matches!(elem, Type::IfaceView(..));
                    for (value, arg) in checked_tail.into_iter().zip(tail) {
                        if elem_needs_borrow
                            && !(self.checker.types.is_move(value.ty)
                                || matches!(value.ty, Type::IfaceView(..)))
                        {
                            self.borrow_variadic_place(&value, &exclusive)?;
                        }
                        let coerced = if let Type::IfaceView(iface, false) = elem {
                            self.check_iface_cast(value, iface, false, arg.span)?
                        } else {
                            self.coerce_to(value, elem, arg.span)?
                        };
                        self.hold_expr_borrows(&coerced);
                        elems.push(coerced);
                    }
                    if !elems.is_empty() && self.checker.types.width_trits(elem) != 0 {
                        let len = u32::try_from(elems.len()).map_err(|_| {
                            CompileError::new(span, "variadic argument count exceeds u32")
                        })?;
                        self.checker
                            .types
                            .intern_vec_checked(elem, len)
                            .map_err(|m| CompileError::new(span, m))?;
                    }
                    packed = Some(TypedExpr {
                        kind: TypedExprKind::MakeSlice {
                            elems,
                            slice_id: sid,
                        },
                        ty: Type::Slice(sid),
                        span,
                    });
                }
            }
            Ok(())
        })();
        self.active_borrows.truncate(saved_borrows);
        args_res?;

        if let Some(h) = hint {
            let has_unbound = generic_params.iter().any(|gp| match gp {
                GenericParam::Type { name, .. } => !infer_subst.types.contains_key(name),
                GenericParam::Const { name, .. } => !infer_subst.consts.contains_key(name),
            });
            if has_unbound {
                let mut ret_subst = pre_subst;
                let mut ret_exp = HashSet::new();
                if unify_type_ref(
                    return_type,
                    h,
                    def_mod,
                    self.all_scopes,
                    generic_params,
                    &mut ret_subst,
                    &mut ret_exp,
                    self.checker,
                    false,
                    span,
                )
                .is_ok()
                {
                    for (k, v) in ret_subst.types {
                        infer_subst.types.entry(k).or_insert(v);
                    }
                    for (k, v) in ret_subst.consts {
                        infer_subst.consts.entry(k).or_insert(v);
                    }
                }
            }
        }

        let mut mono_args = Vec::with_capacity(generic_params.len());
        for gp in generic_params {
            match gp {
                GenericParam::Type { name, .. } => {
                    let Some(&ty) = infer_subst.types.get(name) else {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "cannot infer generic type parameter `{name}` for '{display_name}'; specify `<...>` explicitly"
                            ),
                        ));
                    };
                    mono_args.push(MonoArg::Type(ty));
                }
                GenericParam::Const { name, .. } => {
                    let Some(&(val, _)) = infer_subst.consts.get(name) else {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "cannot infer const generic parameter `{name}` for '{display_name}'; specify `<...>` explicitly"
                            ),
                        ));
                    };
                    mono_args.push(MonoArg::Const(val));
                }
            }
        }

        let sig = instantiate_fn(self.checker, mono_args, span)?;

        for a in 0..arg_paths.len() {
            for b in (a + 1)..arg_paths.len() {
                if (arg_paths[a].1 || arg_paths[b].1)
                    && paths_overlap(&arg_paths[a].2, &arg_paths[b].2)
                {
                    return Err(CompileError::new(
                        span,
                        "cannot pass overlapping mutable `var` or `move` arguments to the same call",
                    ));
                }
            }
        }

        let mut final_args = Vec::with_capacity(sig.params.len());
        let mut all_checked = Vec::with_capacity(sig.params.len());
        let mut all_spans = Vec::with_capacity(sig.params.len());
        if let Some(rc) = recv_checked_opt {
            all_spans.push(rc.span);
            all_checked.push(rc);
        }
        for (ce, ast_e) in checked_explicit.into_iter().zip(arg_exprs) {
            all_spans.push(ast_e.span);
            all_checked.push(ce);
        }

        for ((checked, arg_span), (pmode, _, pty)) in
            all_checked.into_iter().zip(all_spans).zip(&sig.params)
        {
            if *pmode == ParamMode::Var {
                if checked.ty != *pty {
                    return Err(CompileError::new(
                        arg_span,
                        format!(
                            "`var` parameter prohibits implicit widening: expected `{}`, found `{}`",
                            self.checker.types.type_name(*pty),
                            self.checker.types.type_name(checked.ty)
                        ),
                    ));
                }
                final_args.push(checked);
            } else {
                final_args.push(self.coerce_to(checked, *pty, arg_span)?);
            }
        }

        final_args.extend(packed);
        self.propagate_var_argument_borrows(Some(sig.id), &sig.params, &final_args, span)?;
        Ok(TypedExpr {
            kind: TypedExprKind::Call {
                func: sig.id,
                args: final_args,
            },
            ty: sig.return_type,
            span,
        })
    }

    fn has_value(&self, name: &str) -> bool {
        self.lookup_local_only(name).is_some()
            || self.scope.visible_globals.contains_key(name)
            || self.func_scopes.iter().any(|s| s.contains_key(name))
            || self.scope.visible_funcs.contains_key(name)
            || self.scope.visible_generic_funcs.contains_key(name)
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
                if !decl.generics.is_empty() {
                    return Err(CompileError::new(
                        decl.span,
                        "generic local functions inside function bodies are not supported",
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
                    let ty = resolve_type(
                        &p.ty,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.checker,
                        &self.subst,
                        true,
                        self.mono_depth,
                    )?;
                    params.push((
                        p.mode,
                        p.name.clone(),
                        param_type(&mut self.checker.types, p, ty),
                    ));
                }
                let ret_ty = resolve_type(
                    &decl.return_type,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
                )?;
                let cache_key = (decl.span.start, decl.span.end);
                let fid = if let Some(&existing) = self.local_func_cache.get(&cache_key) {
                    existing
                } else {
                    let id = FuncId(self.checker.funcs.len());
                    self.checker.funcs.push(None);
                    self.local_func_cache.insert(cache_key, id);
                    id
                };
                let symbol = format!("{}__{}__{}", self.symbol_prefix, decl.name, fid.0);
                let sig = FuncSig {
                    id: fid,
                    owner_mod: self.scope.mod_id,
                    is_pub: false,
                    symbol,
                    is_variadic: decl.params.last().is_some_and(|p| p.is_variadic),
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
                    init: InitState::with_globals(self.checker.global_borrows.clone()),
                    checker: self.checker,
                    scope: self.scope,
                    all_scopes: self.all_scopes,
                    local_scopes: vec![HashMap::new()],
                    func_scopes: self.func_scopes.clone(),
                    block_owned_stack: Vec::new(),
                    locals: Vec::new(),
                    return_type: sig.return_type,
                    loop_stack: Vec::new(),
                    reachable: true,
                    in_global_init: false,
                    in_unsafe: false,
                    active_borrows: Vec::new(),
                    expr_borrows: Box::default(),
                    symbol_prefix: sig.symbol.clone(),
                    subst: self.subst.clone(),
                    mono_depth: self.mono_depth,
                    local_func_cache: HashMap::new(),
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
                    nested.register_param_borrows(pid, *pty);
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
                nested.finish_var_param_clears(sig.id);
                nested.finish_global_returns(sig.id);
                self.checker.funcs[sig.id.0] = Some(TypedFunc {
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
                    self.pop_borrow_scope();
                    return Err(e);
                }
            };
            stmts.extend(checked);
        }

        let owned_locals = self.block_owned_stack.pop().unwrap_or_default();
        self.func_scopes.pop();
        self.pop_borrow_scope();
        Ok(TypedBlock {
            owned_locals,
            stmts,
        })
    }

    fn type_has_interior_mut(ty: Type) -> bool {
        matches!(ty, Type::Struct(_) | Type::List(_) | Type::Vec(_))
    }

    fn root_allows_interior_mut(&self, id: VarId, is_global: bool) -> bool {
        if is_global {
            let g = &self.checker.globals[id.0];
            g.is_var || Self::type_has_interior_mut(g.ty)
        } else {
            let local = &self.locals[id.0];
            local.is_var
                || ((!local.is_param || local.is_move_param)
                    && Self::type_has_interior_mut(local.ty))
        }
    }

    fn resolve_assign_place(
        &mut self,
        target: &AssignTarget,
    ) -> Result<(TypedPlace, Option<PlacePath>, bool, bool, String), CompileError> {
        let mut path_steps = Vec::new();
        let mut place_steps = Vec::new();
        let (place_root, var_root_pair, root_is_var, interior_root_var, mut cur_ty, label_name) =
            match &target.root {
                AssignRoot::Ident(base) => {
                    if let Some(entry) = self.lookup_local_only(base) {
                        let interior_ok = self.root_allows_interior_mut(entry.id, false);
                        (
                            TypedPlaceRoot::Var {
                                id: entry.id,
                                is_global: false,
                            },
                            Some((entry.id, false)),
                            entry.is_var,
                            interior_ok,
                            entry.ty,
                            base.clone(),
                        )
                    } else if let Some(entry) = self.lookup_global(base, target.span)? {
                        let interior_ok = self.root_allows_interior_mut(entry.id, true);
                        (
                            TypedPlaceRoot::Var {
                                id: entry.id,
                                is_global: true,
                            },
                            Some((entry.id, true)),
                            entry.is_var,
                            interior_ok,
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
                                self.checker.types.type_name(ptr_typed.ty)
                            ),
                        ));
                    };
                    let pdef = self.checker.types.ptr_def(pid).clone();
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
                                self.checker.types.type_name(cur_ty)
                            ),
                        ));
                    };
                    let sdef = &self.checker.types.structs[sid.0];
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
                        if matches!(cur_ty, Type::List(_)) || self.checker.types.is_move(cur_ty) {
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
                                self.checker.types.type_name(idx_checked.ty)
                            ),
                        ));
                    }
                    let idx_i27 = self.coerce_to(idx_checked, Type::I27, idx_expr.span)?;
                    match cur_ty {
                        Type::Vec(vid) => {
                            let vdef = self.checker.types.vecs[vid.0].clone();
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
                            let ldef = self.checker.types.lists[lid.0].clone();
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
                                    self.checker.types.type_name(cur_ty)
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
            interior_root_var && all_fields_var,
            label_name,
        ))
    }

    #[inline(never)]
    fn type_check_stmt(&mut self, stmt: &Stmt) -> Result<Vec<TypedStmt>, CompileError> {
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
                        self.checker,
                        &self.subst,
                        true,
                        self.mono_depth,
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
                let (place, path_opt, is_fully_var, can_mutate_interior, label_name) =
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
                            if !can_mutate_interior {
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
                                if !can_mutate_interior {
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
                                if self.checker.types.contains_iface_view(place.ty) {
                                    self.store_value(path_opt, &coerced)?;
                                }
                                Ok(vec![TypedStmt::Assign {
                                    target: place,
                                    value: coerced,
                                }])
                            } else {
                                if !is_global
                                    && self.locals[id.0].is_param
                                    && self.locals[id.0].name == "self"
                                    && self.locals[id.0].ty.is_composite()
                                {
                                    return Err(CompileError::new(
                                        *span,
                                        "cannot reassign composite method receiver `self`; mutate its `var` fields instead",
                                    ));
                                }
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
                    if let TypedPlaceRoot::Var { id, is_global } = &place.root {
                        if !has_projection
                            && !*is_global
                            && self.locals[id.0].is_param
                            && self.locals[id.0].name == "self"
                            && self.locals[id.0].ty.is_composite()
                        {
                            return Err(CompileError::new(
                                *span,
                                "cannot reassign composite method receiver `self`; mutate its `var` fields instead",
                            ));
                        }
                    }
                    let allowed = if has_projection {
                        can_mutate_interior
                    } else {
                        is_fully_var
                    };
                    if !allowed {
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
                        let elem = self.checker.types.vecs[vid.0].elem;
                        elem.is_numeric() && !(bin_op == BinaryOp::Mod && elem.is_float())
                    } else {
                        place.ty.is_numeric() && !(bin_op == BinaryOp::Mod && place.ty.is_float())
                    };
                    if !valid_compound {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "invalid compound assignment on type '{}'",
                                self.checker.types.type_name(place.ty)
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
                            self.checker.types.type_name(c.ty)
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
                    Type::Vec(vid) => self.checker.types.vecs[vid.0].elem,
                    Type::List(lid) => self.checker.types.lists[lid.0].elem,
                    Type::Slice(id) => {
                        if *is_var {
                            return Err(CompileError::new(
                                *span,
                                "variadic slices are read-only; cannot iterate with `for var`",
                            ));
                        }
                        self.checker.types.slice_def(id).readonly_elem()
                    }
                    _ => {
                        return Err(CompileError::new(
                            iter.span,
                            format!(
                                "`for` expects a `vec<T, N>` or `list<T>`, found `{}`",
                                self.checker.types.type_name(iter_typed.ty)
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

                self.expr_borrows
                    .var_scope_depth
                    .insert(var_id, self.local_scopes.len() + 1);
                let mut entry_init = self.init.clone();
                let entry_reach = self.reachable;
                let saved_locals = self.locals.len();
                entry_init.retain_below(saved_locals);
                if self.checker.types.contains_iface_view(elem_ty) {
                    let origins = self.expr_origins(&iter_typed);
                    Rc::make_mut(&mut entry_init.borrows)
                        .var_borrows
                        .insert((var_id, false).into(), origins);
                }
                let mut header_init = entry_init.clone();
                header_init.mark_init(var_id);

                let mut typed_body = None;
                let mut final_breaks = Vec::new();
                if *is_var {
                    if let Some(path) = &lock_path {
                        self.expr_borrows.iter_sources.insert(var_id, path.root);
                    }
                }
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

                    this.pop_borrow_scope();
                    res
                })?;
                self.expr_borrows.iter_sources.remove(&var_id);

                let mut exit_states = Vec::new();
                if entry_reach {
                    let mut s = header_init;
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
                entry_init.retain_below(saved_locals);
                let mut header_init = entry_init.clone();

                loop {
                    self.locals.truncate(saved_locals);
                    self.init = header_init.clone();
                    self.reachable = entry_reach;

                    let c = self.check_expr(cond, Some(Type::Bool))?;
                    if c.ty != Type::Bool {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "`while` condition must be `bool`, found `{}`",
                                self.checker.types.type_name(c.ty)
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
                entry_init.retain_below(saved_locals);
                let mut header_init = entry_init.clone();

                loop {
                    self.locals.truncate(saved_locals);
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
                                if self.checker.types.is_move(entry.ty) {
                                    if self.locals[entry.id.0].is_param && !entry.is_move_param {
                                        return Err(CompileError::new(
                                            e.span,
                                            format!(
                                                "cannot return borrowed parameter '{name}' of non-Copy type `{}`",
                                                self.checker.types.type_name(entry.ty)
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
                                    let path = PlacePath {
                                        root: (entry.id, false),
                                        steps: Vec::new(),
                                    };
                                    self.check_exclusive_borrow(&path, e.span, "move")?;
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
                                self.checker.types.type_name(ty)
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
                        self.checker.types.type_name(cur_ty)
                    ),
                ));
            };
            let sdef = &self.checker.types.structs[sid.0];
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

        if is_global {
            self.record_global_access(&(root, true).into(), true, span);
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
        self.expr_borrows
            .var_scope_depth
            .insert(id, self.local_scopes.len());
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
        if self.checker.types.needs_drop(ty) {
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
        self.expr_borrows
            .var_scope_depth
            .insert(id, self.local_scopes.len());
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
            Type::Enum(eid) => vec![false; self.checker.types.enums[eid.0].variants.len()],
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
                        && matches!(scr.ty,Type::Enum(id) if self.checker.types.result_types(id).is_some()) =>
                {
                    normalized = Pattern::Path {
                        path: vec![name.clone()],
                        generics: Vec::new(),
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
                                self.checker.types.type_name(scr.ty)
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
                                    self.checker.types.type_name(scr.ty)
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
                                self.checker.types.type_name(scr.ty)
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
                                self.checker.types.type_name(scr.ty)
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
                                self.checker.types.type_name(scr.ty)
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
                            || !self
                                .checker
                                .types
                                .can_implicit_widen(scr.ty, sig.params[0].2)
                        {
                            return Err(CompileError::new(
                                    *span,
                                    format!(
                                        "predicate function '{name}' must take 1 `val` parameter compatible with `{}` and return `bool`",
                                        self.checker.types.type_name(scr.ty)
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
                                Type::Enum(eid) => self.checker.types.is_unit_only_enum(eid),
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
                                    self.checker.types.type_name(entry.ty),
                                    self.checker.types.type_name(scr.ty)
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
                    generics,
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
                    if !*has_parens && generics.is_empty() && path.len() >= 2 {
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
                                    || !self
                                        .checker
                                        .types
                                        .can_implicit_widen(scr.ty, sig.params[0].2)
                                {
                                    return Err(CompileError::new(
                                        *span,
                                        format!(
                                            "predicate function '{}' must take 1 `val` parameter compatible with `{}` and return `bool`",
                                            path.join("."),
                                            self.checker.types.type_name(scr.ty)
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
                    let enum_ty = if !generics.is_empty() {
                        if enum_path.is_empty() {
                            return Err(CompileError::new(
                                *span,
                                "generic arguments on enum pattern require enum type name",
                            ));
                        }
                        resolve_type(
                            &TypeRef {
                                is_var: false,
                                nullable: false,
                                path: enum_path.to_vec(),
                                generics: generics.clone(),
                                span: *span,
                            },
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.checker,
                            &self.subst,
                            true,
                            self.mono_depth,
                        )?
                    } else if (enum_path.is_empty()
                        || (enum_path.len() == 1 && enum_path[0] == "Result"))
                        && matches!(scr.ty,Type::Enum(id) if self.checker.types.result_types(id).is_some())
                    {
                        scr.ty
                    } else if enum_path.is_empty() {
                        return Err(CompileError::new(
                            *span,
                            "unqualified variant requires a Result scrutinee",
                        ));
                    } else if let Ok(ty) = resolve_type_path(
                        enum_path,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        false,
                        *span,
                    ) {
                        ty
                    } else if let Ok(GenericTypeTemplate::Enum(geid)) = resolve_generic_type_path(
                        enum_path,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        *span,
                    ) {
                        if let Type::Enum(scr_eid) = scr.ty {
                            if self
                                .checker
                                .types
                                .enum_origin(scr_eid)
                                .is_some_and(|(id, _)| id == geid.0)
                            {
                                scr.ty
                            } else {
                                return Err(CompileError::new(
                                    *span,
                                    format!(
                                        "enum pattern `{}.{variant}` does not match scrutinee type `{}`",
                                        enum_path.join("."),
                                        self.checker.types.type_name(scr.ty)
                                    ),
                                ));
                            }
                        } else {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "enum pattern `{}.{variant}` does not match scrutinee type `{}`",
                                    enum_path.join("."),
                                    self.checker.types.type_name(scr.ty)
                                ),
                            ));
                        }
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
                                self.checker.types.type_name(scr.ty)
                            ),
                        ));
                    }
                    let vdef = self.checker.types.enums[eid.0]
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
                                if self.checker.types.is_move(fdef.ty) && !consumes_scrutinee {
                                    return Err(CompileError::new(
                                        *bspan,
                                        format!(
                                            "cannot move non-Copy payload '{bname}' out of borrowed enum; use `match move ...` or `_`"
                                        ),
                                    ));
                                }
                                let bid = self.alloc_pattern_binding(bname, fdef.ty, *bspan)?;
                                if self.checker.types.contains_iface_view(fdef.ty) {
                                    let origins = self.expr_origins(&scr);
                                    Rc::make_mut(&mut self.init.borrows)
                                        .var_borrows
                                        .insert((bid, false).into(), origins);
                                }
                                if self.checker.types.needs_drop(fdef.ty) {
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
                    self.pop_borrow_scope();
                    return Err(e);
                }
            };

            if let TypedPattern::Predicate { func, .. } = &typed_pat {
                self.record_call_sources(
                    BorrowCall::Direct(*func),
                    std::iter::once(&scr),
                    arm.span,
                );
            }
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
            self.pop_borrow_scope();

            let (body, arm_res, arm_span) = body_res?;
            if as_expr {
                let checked = arm_res.as_ref().unwrap();
                self.validate_escape(
                    &self.expr_origins(checked),
                    self.local_scopes.len(),
                    checked.span,
                )?;
                result_ty = Some(match result_ty {
                    None => checked.ty,
                    Some(prev) => self
                        .checker
                        .types
                        .unify_branch(prev, checked.ty)
                        .ok_or_else(|| {
                            CompileError::new(
                                arm_span,
                                format!(
                                    "match arm type `{}` incompatible with `{}`",
                                    self.checker.types.type_name(checked.ty),
                                    self.checker.types.type_name(prev)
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
                    self.checker.types.type_name(scr.ty)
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
        let (place, path_opt, is_fully_var, can_mutate_interior, label_name) =
            self.resolve_assign_place(&target)?;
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
                    self.checker.globals[id.0].ty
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
                let elem_ty = self.checker.types.ptrs[pid.0].elem;
                TypedExpr {
                    kind: TypedExprKind::Deref {
                        ptr: ptr_typed.clone(),
                    },
                    ty: elem_ty,
                    span: expr.span,
                }
            }
        };
        let allowed = if place.steps.is_empty() {
            is_fully_var
        } else {
            can_mutate_interior
        };
        if !allowed {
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
                        let (fidx, fdef) = self.checker.types.structs[sid.0]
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
                        let vdef = self.checker.types.vecs[vid.0].clone();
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
                    let elem_ty = self.checker.types.vecs[vid.0].elem;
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
                    let elem_ty = self.checker.types.lists[lid.0].elem;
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
                TypedExprKind::SliceIndex { slice: target, .. }
                | TypedExprKind::ListIndex { target, .. } => {
                    steps.push(PathStep::DynIndex);
                    cur = target;
                }
                _ => return None,
            }
        }
    }

    fn is_slice_element(expr: &TypedExpr) -> bool {
        match &expr.kind {
            TypedExprKind::SliceIndex { .. } => true,
            TypedExprKind::FieldAccess { base, .. }
            | TypedExprKind::ListIndex { target: base, .. }
            | TypedExprKind::Index { target: base, .. } => Self::is_slice_element(base),
            _ => false,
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
                    if !self.root_allows_interior_mut(*id, *is_global) {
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
                    let pdef = self.checker.types.ptr_def(pid);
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
                    let fdef = &self.checker.types.structs[sid.0].fields[*field_idx];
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

    #[inline(never)]
    fn check_call_with_args(
        &mut self,
        sig: &FuncSig,
        display_name: &str,
        arg_exprs: &[&Expr],
        prechecked_first: Option<TypedExpr>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let typed_args = self.check_call_args(
            Some(sig.id),
            &sig.params,
            sig.is_variadic,
            display_name,
            arg_exprs,
            prechecked_first,
            span,
        )?;
        Ok(TypedExpr {
            kind: TypedExprKind::Call {
                func: sig.id,
                args: typed_args,
            },
            ty: sig.return_type,
            span,
        })
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn check_call_args(
        &mut self,
        callee: Option<FuncId>,
        params: &[(ParamMode, String, Type)],
        is_variadic: bool,
        display_name: &str,
        arg_exprs: &[&Expr],
        prechecked_first: Option<TypedExpr>,
        span: Span,
    ) -> Result<Vec<TypedExpr>, CompileError> {
        if self.in_global_init {
            return Err(CompileError::new(
                span,
                "function calls are not allowed in global initializers",
            ));
        }
        let fixed = params.len() - usize::from(is_variadic);
        if arg_exprs.len() < fixed || (!is_variadic && arg_exprs.len() != fixed) {
            return Err(CompileError::new(
                span,
                format!(
                    "callable '{display_name}' expects {} arguments, found {}",
                    params.len(),
                    arg_exprs.len()
                ),
            ));
        }

        let mut typed_args = Vec::with_capacity(arg_exprs.len());
        let mut arg_paths: Vec<(usize, bool, Type, PlacePath)> = Vec::new();
        let mut pre_first = prechecked_first;
        let saved_borrows = self.active_borrows.len();

        let args_res: Result<(), CompileError> = (|| {
            for (idx, (arg, (pmode, _, pty))) in arg_exprs.iter().zip(&params[..fixed]).enumerate()
            {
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
                                    self.checker.types.type_name(*pty),
                                    self.checker.types.type_name(typed.ty)
                                ),
                            ));
                        }
                        if let Some(path) = path_opt {
                            arg_paths.push((idx, true, *pty, path.clone()));
                            self.active_borrows.push(ActiveBorrow {
                                source: ActiveSource::Place(path),
                                exclusive: false,
                                reason: "mutable call argument",
                            });
                        }
                        self.hold_expr_borrows(&typed);
                        typed_args.push(typed);
                    }
                    ParamMode::Move => {
                        let checked = if idx == 0 {
                            if let Some(pf) = pre_first.take() {
                                self.validate_move_self_receiver(&pf, arg.span)?;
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
                        let coerced = self.coerce_to(checked, *pty, arg.span)?;
                        self.hold_expr_borrows(&coerced);
                        typed_args.push(coerced);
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
                        let coerced = self.coerce_to(checked, *pty, arg.span)?;
                        if let Some(path) = self.extract_path_from_typed_expr(&coerced) {
                            if self.checker.types.is_move(*pty) {
                                self.active_borrows.push(ActiveBorrow {
                                    source: ActiveSource::Place(path.clone()),
                                    exclusive: false,
                                    reason: "borrowed call argument",
                                });
                            }
                            arg_paths.push((idx, false, *pty, path));
                        }
                        self.hold_expr_borrows(&coerced);
                        typed_args.push(coerced);
                    }
                }
            }
            if is_variadic {
                let Type::Slice(slice_id) = params[fixed].2 else {
                    unreachable!("variadic parameter type")
                };
                let exclusive = arg_paths
                    .iter()
                    .filter(|p| p.1)
                    .map(|p| &p.3)
                    .collect::<Vec<_>>();
                typed_args.push(self.check_variadic_args(
                    slice_id,
                    &arg_exprs[fixed..],
                    None,
                    &exclusive,
                    span,
                )?);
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

        self.propagate_var_argument_borrows(callee, params, &typed_args, span)?;
        Ok(typed_args)
    }

    fn spread_element(&self, source: &TypedExpr) -> Result<Type, CompileError> {
        match source.ty {
            Type::Vec(id) => Ok(self.checker.types.vecs[id.0].elem),
            Type::List(id) => Ok(self.checker.types.lists[id.0].elem),
            Type::Slice(id) => Ok(self.checker.types.slice_def(id).elem),
            _ => Err(CompileError::new(
                source.span,
                "spread requires a vector, list, or variadic slice",
            )),
        }
    }

    fn borrow_variadic_place(
        &mut self,
        value: &TypedExpr,
        exclusive: &[&PlacePath],
    ) -> Result<(), CompileError> {
        if let Some(path) = self.extract_path_from_typed_expr(value) {
            if exclusive.iter().any(|other| paths_overlap(other, &path)) {
                return Err(CompileError::new(
                    value.span,
                    "variadic argument overlaps a mutable or move argument",
                ));
            }
            self.check_shared_borrow(&path, value.span)?;
            self.active_borrows.push(ActiveBorrow {
                source: ActiveSource::Place(path),
                exclusive: false,
                reason: "variadic argument",
            });
        }
        Ok(())
    }

    #[inline(never)]
    fn check_variadic_args(
        &mut self,
        slice_id: crate::types::SliceId,
        args: &[&Expr],
        mut first: Option<TypedExpr>,
        exclusive: &[&PlacePath],
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let elem = self.checker.types.slice_def(slice_id).elem;
        let ty = Type::Slice(slice_id);
        if let [arg] = args {
            if let ExprKind::Spread(source) = &arg.kind {
                let source = match first {
                    Some(s) => s,
                    None => self.check_expr(source, None)?,
                };
                let actual = self.spread_element(&source)?;
                if actual != elem
                    && !matches!((actual, elem), (Type::IfaceView(a,true),Type::IfaceView(b,false)) if a == b)
                {
                    return Err(CompileError::new(
                        arg.span,
                        format!(
                            "spread requires identical element layouts: expected {}, found {}",
                            self.checker.types.type_name(elem),
                            self.checker.types.type_name(actual)
                        ),
                    ));
                }
                self.borrow_variadic_place(&source, exclusive)?;
                self.hold_expr_borrows(&source);
                return Ok(TypedExpr {
                    kind: TypedExprKind::SpreadSlice {
                        source: Box::new(source),
                        slice_id,
                    },
                    ty,
                    span,
                });
            }
        }
        let mut elems = Vec::with_capacity(args.len());
        for arg in args {
            if matches!(arg.kind, ExprKind::Spread(_)) {
                return Err(CompileError::new(
                    arg.span,
                    "spread cannot be mixed with other variadic arguments",
                ));
            }
            let value = match first.take() {
                Some(value) => value,
                None => self.check_expr(arg, Some(elem))?,
            };
            let value = if let Type::IfaceView(iface, false) = elem {
                self.check_iface_cast(value, iface, false, arg.span)?
            } else {
                self.coerce_to(value, elem, arg.span)?
            };
            if self.checker.types.is_move(elem) || self.checker.types.contains_iface_view(elem) {
                let borrow_source = match &value.kind {
                    TypedExprKind::Cast { expr: inner, .. } => inner.as_ref(),
                    _ => &value,
                };
                self.borrow_variadic_place(borrow_source, exclusive)?;
            }
            self.hold_expr_borrows(&value);
            elems.push(value);
        }
        if !elems.is_empty() && self.checker.types.width_trits(elem) != 0 {
            let len = u32::try_from(elems.len())
                .map_err(|_| CompileError::new(span, "variadic argument count exceeds u32"))?;
            self.checker
                .types
                .intern_vec_checked(elem, len)
                .map_err(|m| CompileError::new(span, m))?;
        }
        Ok(TypedExpr {
            kind: TypedExprKind::MakeSlice { elems, slice_id },
            ty,
            span,
        })
    }

    #[inline(never)]
    fn check_iface_call(
        &mut self,
        receiver: TypedExpr,
        iface_id: crate::types::IfaceId,
        is_var: bool,
        name: &str,
        args: &[Expr],
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let iface = &self.checker.types.ifaces[iface_id.0];
        let (method_idx, method) = iface
            .methods
            .iter()
            .enumerate()
            .find(|(_, m)| m.name == name)
            .ok_or_else(|| {
                CompileError::new(
                    span,
                    format!("interface '{}' has no method '{name}'", iface.name),
                )
            })?;
        match method.self_mode {
            Some(SelfParam::Val) => {}
            Some(SelfParam::Var) if is_var => {}
            Some(SelfParam::Var) => {
                return Err(CompileError::new(
                    span,
                    "var self method requires a mutable interface view",
                ))
            }
            _ => {
                return Err(CompileError::new(
                    span,
                    "method cannot be called through an interface view",
                ))
            }
        }
        let params: Vec<_> = method
            .params
            .iter()
            .map(|&(mode, ty)| (mode, String::new(), ty))
            .collect();
        let is_variadic = method.is_variadic;
        let ty = method.return_type;
        let mut_self = method.self_mode == Some(SelfParam::Var);
        if mut_self
            && (Self::is_slice_element(&receiver)
                || self
                    .expr_origins(&receiver)
                    .iter()
                    .any(|o| o.from_readonly_slice))
        {
            return Err(CompileError::new(
                span,
                "cannot mutably borrow a variadic slice element",
            ));
        }
        let arg_exprs = args.iter().collect::<Vec<_>>();
        let recv_path = self.extract_path_from_typed_expr(&receiver);
        if let Some(path) = &recv_path {
            if mut_self {
                self.check_exclusive_borrow(path, span, "mutably call")?;
            } else {
                self.check_shared_borrow(path, span)?;
            }
        }
        let recv_origins = self.receiver_origins(&receiver);
        self.hold_origins(&recv_origins);
        let args =
            self.check_call_args(None, &params, is_variadic, name, &arg_exprs, None, span)?;
        self.propagate_receiver_borrows(&recv_origins, recv_path.as_ref(), mut_self, &args, span)?;
        Ok(TypedExpr {
            kind: TypedExprKind::IfaceCall {
                receiver: Box::new(receiver),
                iface_id,
                method_idx,
                args,
            },
            ty,
            span,
        })
    }

    #[inline(never)]
    fn check_iface_cast(
        &mut self,
        inner: TypedExpr,
        iface_id: crate::types::IfaceId,
        is_var: bool,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let ty = Type::IfaceView(iface_id, is_var);
        if matches!(inner.ty, Type::IfaceView(..)) {
            return self.coerce_to(inner, ty, span);
        }
        if is_var {
            self.validate_mutable_lvalue_from_typed(&inner)?;
        } else if let Some(path) = self.extract_path_from_typed_expr(&inner) {
            self.check_shared_borrow(&path, span)?;
        }
        let methods = self.checker.require_iface_impl(
            inner.ty,
            iface_id,
            ModuleId(self.scope.mod_id),
            self.all_scopes,
            self.mono_depth,
            span,
        )?;
        let vtable_id = self.checker.types.intern_vtable(
            inner.ty,
            iface_id,
            methods.iter().map(|m| m.id.0).collect(),
        );
        Ok(TypedExpr {
            kind: TypedExprKind::MakeIfaceView {
                expr: Box::new(inner),
                vtable_id,
                is_var,
            },
            ty,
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
                    self.checker.types.type_name(lt.ty),
                    self.checker.types.type_name(rt.ty)
                ),
            ));
        }
        let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
            CompileError::new(
                span,
                format!(
                    "incompatible operand types `{}` and `{}` for `cmp`",
                    self.checker.types.type_name(lt.ty),
                    self.checker.types.type_name(rt.ty)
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

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn check_method_call(
        &mut self,
        recv_expr: &Expr,
        method: &str,
        explicit_args: &[Expr],
        generics: &[TypeArg],
        hint: Option<Type>,
        span: Span,
        is_infix: bool,
    ) -> Result<TypedExpr, CompileError> {
        if method == "cmp"
            && generics.is_empty()
            && explicit_args.len() == 1
            && Self::is_untyped_literal(recv_expr)
        {
            return self.check_cmp3(recv_expr, &explicit_args[0], span);
        }
        let recv_is_move = matches!(unwrap_parens(recv_expr).kind, ExprKind::Move(_));
        let recv_typed = if recv_is_move {
            self.check_expr_consume(recv_expr, None)?
        } else {
            self.check_expr(recv_expr, None)?
        };
        self.check_method_call_on_receiver(
            recv_expr,
            recv_typed,
            recv_is_move,
            method,
            explicit_args,
            generics,
            hint,
            span,
            is_infix,
        )
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn check_method_call_on_receiver(
        &mut self,
        recv_expr: &Expr,
        recv_typed: TypedExpr,
        recv_is_move: bool,
        method: &str,
        explicit_args: &[Expr],
        generics: &[TypeArg],
        hint: Option<Type>,
        span: Span,
        is_infix: bool,
    ) -> Result<TypedExpr, CompileError> {
        if let Type::IfaceView(iface_id, is_var) = recv_typed.ty {
            if !generics.is_empty() || (is_infix && explicit_args.len() != 1) {
                return Err(CompileError::new(
                    span,
                    "invalid interface method invocation",
                ));
            }
            return self.check_iface_call(
                recv_typed,
                iface_id,
                is_var,
                method,
                explicit_args,
                span,
            );
        }
        if matches!(recv_typed.ty, Type::Slice(_)) && matches!(method, "len" | "is_empty") {
            if !generics.is_empty() || !explicit_args.is_empty() || is_infix {
                return Err(CompileError::new(
                    span,
                    format!("invalid arguments to slice.{method}"),
                ));
            }
            let len = TypedExpr {
                kind: TypedExprKind::SliceLen {
                    slice: Box::new(recv_typed),
                },
                ty: Type::I27,
                span,
            };
            return if method == "len" {
                Ok(len)
            } else {
                Ok(TypedExpr {
                    kind: TypedExprKind::Binary {
                        op: BinaryOp::Eq,
                        lhs: Box::new(len),
                        rhs: Box::new(TypedExpr {
                            kind: TypedExprKind::IntConst(0),
                            ty: Type::I27,
                            span,
                        }),
                    },
                    ty: Type::Bool,
                    span,
                })
            };
        }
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
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "built-in method `string.{method}` does not take generic parameters"
                        ),
                    ));
                }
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
            && generics.is_empty()
            && recv_typed.ty.is_int()
            && explicit_args.len() == 1
            && !self
                .checker
                .methods
                .contains_key(&(recv_typed.ty, "cmp".to_string()))
            && !self
                .scope
                .visible_ext_methods
                .contains_key(&(recv_typed.ty, "cmp".to_string()))
            && self
                .collect_generic_ext_candidates(recv_typed.ty, "cmp", span)?
                .is_empty()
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
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!("built-in method `vec.{method}` does not take generic parameters"),
                    ));
                }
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
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!("built-in method `list.{method}` does not take generic parameters"),
                    ));
                }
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
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!("built-in method `ptr.{method}` does not take generic parameters"),
                    ));
                }
                return Ok(builtin);
            }
        }

        if let Some(result) = self.call_generic_iface_method(
            recv_typed.ty,
            method,
            Some((recv_expr, &recv_typed)),
            explicit_args,
            generics,
            hint,
            span,
        )? {
            return Ok(result);
        }
        if let Some(sig) = self.checker.find_impl_method(
            recv_typed.ty,
            method,
            false,
            1 + explicit_args.len(),
            ModuleId(self.scope.mod_id),
            self.all_scopes,
            self.mono_depth,
            span,
        )? {
            if !generics.is_empty() || (is_infix && explicit_args.len() != 1) {
                return Err(CompileError::new(
                    span,
                    format!("invalid arguments to interface method '{method}'"),
                ));
            }
            let mut args = vec![recv_expr];
            args.extend(explicit_args);
            return self.check_call_with_args(&sig, method, &args, Some(recv_typed), span);
        }

        if let Some(inherent) = self
            .checker
            .methods
            .get(&(recv_typed.ty, method.to_string()))
            .cloned()
        {
            if !generics.is_empty() {
                return Err(CompileError::new(
                    span,
                    format!(
                        "method `{}.{method}` does not declare method-level generic parameters",
                        self.checker.types.type_name(recv_typed.ty)
                    ),
                ));
            }
            if inherent.owner_mod != self.scope.mod_id && !inherent.is_pub {
                return Err(CompileError::new(
                    span,
                    format!(
                        "method '{method}' on `{}` is private (requires `pub`)",
                        self.checker.types.type_name(recv_typed.ty)
                    ),
                ));
            }
            if method == "drop"
                && matches!(
                    recv_typed.ty,
                    Type::Struct(sid) if self.checker.types.structs[sid.0].drop_fn.is_some()
                )
            {
                return Err(CompileError::new(
                    span,
                    "explicit call to destructor `drop` is forbidden",
                ));
            }
            if is_infix && inherent.params.len() != 2 {
                return Err(CompileError::new(
                    span,
                    format!(
                        "infix method '{method}' must accept exactly 1 explicit argument (found {})",
                        inherent.params.len().saturating_sub(1)
                    ),
                ));
            }
            let mut all_args = Vec::with_capacity(1 + explicit_args.len());
            all_args.push(recv_expr);
            for a in explicit_args {
                all_args.push(a);
            }
            return self.check_call_with_args(&inherent, method, &all_args, Some(recv_typed), span);
        }

        if let Type::Struct(sid) = recv_typed.ty {
            if let Some(&m_idx) = self
                .checker
                .concrete_generic_methods
                .get(&(sid, method.to_string()))
            {
                let (def_mod, st_decl) = self.checker.concrete_struct_decls[&sid];
                let mdecl = &st_decl.methods[m_idx];
                if let Some(sp) = mdecl.self_param {
                    if def_mod.0 != self.scope.mod_id && !mdecl.is_pub {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "method '{method}' on `{}` is private (requires `pub`)",
                                self.checker.types.type_name(recv_typed.ty)
                            ),
                        ));
                    }
                    if is_infix && mdecl.params.len() != 1 {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "infix method '{method}' must accept exactly 1 explicit argument (found {})",
                                mdecl.params.len()
                            ),
                        ));
                    }
                    let all_scopes = self.all_scopes;
                    let mono_depth = self.mono_depth;
                    let arg_refs: Vec<&Expr> = explicit_args.iter().collect();
                    let dummy_recv_tr = TypeRef {
                        is_var: false,
                        nullable: false,
                        path: vec![st_decl.name.clone()],
                        generics: Vec::new(),
                        span: mdecl.span,
                    };
                    return self.check_generic_call_inferred(
                        method,
                        def_mod,
                        &mdecl.generics,
                        Some((sp, &dummy_recv_tr)),
                        &mdecl.params,
                        &mdecl.return_type,
                        SubstEnv::empty(),
                        generics,
                        &arg_refs,
                        Some((recv_expr, recv_typed)),
                        hint,
                        span,
                        |checker, method_args, sp| {
                            checker.instantiate_concrete_struct_method(
                                sid,
                                m_idx,
                                method_args,
                                all_scopes,
                                mono_depth,
                                sp,
                            )
                        },
                    );
                }
            }
            if let Some((gsid_idx, struct_args_ref)) = self.checker.types.struct_origin(sid) {
                let gsid = GenericStructId(gsid_idx);
                let struct_args = struct_args_ref.to_vec();
                let (def_mod, st_decl) = self.checker.generic_structs[gsid.0];
                if let Some((m_idx, mdecl)) = st_decl
                    .methods
                    .iter()
                    .enumerate()
                    .find(|(_, m)| m.name == method && m.self_param.is_some())
                {
                    if def_mod.0 != self.scope.mod_id && !mdecl.is_pub {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "method '{method}' on `{}` is private (requires `pub`)",
                                self.checker.types.type_name(recv_typed.ty)
                            ),
                        ));
                    }
                    if method == "drop" && self.checker.types.structs[sid.0].drop_fn.is_some() {
                        return Err(CompileError::new(
                            span,
                            "explicit call to destructor `drop` is forbidden",
                        ));
                    }
                    if is_infix && mdecl.params.len() != 1 {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "infix method '{method}' must accept exactly 1 explicit argument (found {})",
                                mdecl.params.len()
                            ),
                        ));
                    }
                    let pre_subst = build_subst_from_mono(
                        &st_decl.generics,
                        &struct_args,
                        def_mod,
                        self.all_scopes,
                        self.checker,
                    )?;
                    let all_scopes = self.all_scopes;
                    let mono_depth = self.mono_depth;
                    let arg_refs: Vec<&Expr> = explicit_args.iter().collect();
                    let dummy_recv_tr = TypeRef {
                        is_var: false,
                        nullable: false,
                        path: vec![st_decl.name.clone()],
                        generics: st_decl
                            .generics
                            .iter()
                            .map(|gp| {
                                let (gn, gs) = generic_param_name(gp);
                                TypeArg::Type(TypeRef {
                                    is_var: false,
                                    nullable: false,
                                    path: vec![gn.to_string()],
                                    generics: Vec::new(),
                                    span: gs,
                                })
                            })
                            .collect(),
                        span: mdecl.span,
                    };
                    return self.check_generic_call_inferred(
                        method,
                        def_mod,
                        &mdecl.generics,
                        Some((mdecl.self_param.unwrap(), &dummy_recv_tr)),
                        &mdecl.params,
                        &mdecl.return_type,
                        pre_subst,
                        generics,
                        &arg_refs,
                        Some((recv_expr, recv_typed)),
                        hint,
                        span,
                        |checker, method_args, sp| {
                            checker.instantiate_struct_method(
                                gsid,
                                m_idx,
                                &struct_args,
                                method_args,
                                sid,
                                all_scopes,
                                mono_depth,
                                sp,
                            )
                        },
                    );
                }
            }
        }

        if generics.is_empty() {
            if let Some(binding) = self
                .scope
                .visible_ext_methods
                .get(&(recv_typed.ty, method.to_string()))
            {
                let sig = binding.resolve(span)?;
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
                return self.check_call_with_args(&sig, method, &all_args, Some(recv_typed), span);
            }
        }

        let ext_candidates = self.collect_generic_ext_candidates(recv_typed.ty, method, span)?;
        if !ext_candidates.is_empty() {
            let mut matching: Vec<GenericExtId> = Vec::new();
            for geid in ext_candidates {
                let (def_mod, decl) = self.checker.generic_exts[geid.0];
                let Some(sp) = decl.self_param else {
                    continue;
                };
                let Some(recv_tr) = &decl.receiver else {
                    continue;
                };
                let mut trial_subst = SubstEnv::empty();
                let mut trial_exp = HashSet::new();
                if unify_type_ref(
                    recv_tr,
                    recv_typed.ty,
                    def_mod,
                    self.all_scopes,
                    &decl.generics,
                    &mut trial_subst,
                    &mut trial_exp,
                    self.checker,
                    sp != SelfParam::Var,
                    recv_typed.span,
                )
                .is_ok()
                {
                    matching.push(geid);
                }
            }
            if matching.len() > 1 {
                return Err(CompileError::new(
                    span,
                    format!(
                        "ambiguous generic extension method '{method}' on `{}`",
                        self.checker.types.type_name(recv_typed.ty)
                    ),
                ));
            }
            if let Some(&geid) = matching.first() {
                let (def_mod, decl) = self.checker.generic_exts[geid.0];
                let sp = decl.self_param.unwrap();
                let recv_tr = decl.receiver.as_ref().unwrap();
                if is_infix && decl.params.len() != 1 {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "infix method '{method}' must accept exactly 1 explicit argument (found {})",
                            decl.params.len()
                        ),
                    ));
                }
                let all_scopes = self.all_scopes;
                let mono_depth = self.mono_depth;
                let arg_refs: Vec<&Expr> = explicit_args.iter().collect();
                return self.check_generic_call_inferred(
                    method,
                    def_mod,
                    &decl.generics,
                    Some((sp, recv_tr)),
                    &decl.params,
                    &decl.return_type,
                    SubstEnv::empty(),
                    generics,
                    &arg_refs,
                    Some((recv_expr, recv_typed)),
                    hint,
                    span,
                    |checker, method_args, sp| {
                        checker.instantiate_ext_method(
                            geid,
                            method_args,
                            all_scopes,
                            mono_depth,
                            sp,
                        )
                    },
                );
            }
        } else if !generics.is_empty()
            && self
                .scope
                .visible_ext_methods
                .contains_key(&(recv_typed.ty, method.to_string()))
        {
            return Err(CompileError::new(
                span,
                format!(
                    "extension method `{}.{method}` does not declare generic parameters",
                    self.checker.types.type_name(recv_typed.ty)
                ),
            ));
        }

        Err(CompileError::new(
            span,
            format!(
                "type `{}` has no method '{method}'",
                self.checker.types.type_name(recv_typed.ty)
            ),
        ))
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
        let pdef = self.checker.types.ptrs[pid.0].clone();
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
                            self.checker.types.type_name(cnt.ty)
                        ),
                    ));
                }
                let cnt_i27 = self.coerce_to(cnt, Type::I27, explicit_args[0].span)?;
                let stride = self.checker.types.width_trits(pdef.elem);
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
        let ldef = self.checker.types.lists[lid.0].clone();
        let err_struct = Type::Struct(self.checker.types.error_struct);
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
                            self.checker.types.type_name(recv_typed.ty)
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
                    let res_id = self.checker.types.intern_result(Type::Unit, err_struct);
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
                let res_id = self.checker.types.intern_result(ldef.elem, err_struct);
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
        let vdef = self.checker.types.vecs[vid.0].clone();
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
                            self.checker.types.type_name(recv_typed.ty)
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
                            self.checker.types.type_name(recv_typed.ty)
                        ),
                    ));
                }
                let rhs = self.check_expr(&explicit_args[0], Some(Type::Vec(vid)))?;
                if rhs.ty != Type::Vec(vid) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`dot` operand type mismatch: expected `{}`, found `{}`",
                            self.checker.types.type_name(Type::Vec(vid)),
                            self.checker.types.type_name(rhs.ty)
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
                                self.checker.types.type_name(rhs.ty)
                            ),
                        ));
                    };
                    let rv = self.checker.types.vecs[rvid.0].clone();
                    if rv.len != vdef.len || !rv.elem.is_int() {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "`tdot` incompatible operands `{}` and `{}`",
                                self.checker.types.type_name(Type::Vec(vid)),
                                self.checker.types.type_name(rhs.ty)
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
                        .checker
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
                                self.checker.types.type_name(Type::Vec(vid)),
                                self.checker.types.type_name(expected_trit_ty),
                                self.checker.types.type_name(rhs.ty)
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
                            self.checker.types.type_name(Type::Vec(vid))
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
                        is_var: false,
                        nullable: false,
                        path: vec!["Result".into()],
                        generics: generics.clone(),
                        span: expr.span,
                    },
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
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
        if self.checker.types.result_types(eid).is_none() {
            return Ok(None);
        }
        let fields = self.checker.types.enums[eid.0].variants[idx].fields.clone();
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

    fn type_check_expr(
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
                    Type::Enum(eid) => self.checker.types.result_types(eid),
                    _ => None,
                }
                .ok_or_else(|| err("error propagation requires a function returning Result"))?
                .1;
                let value = self.check_expr_consume(inner, None)?;
                let Type::Enum(result_enum) = value.ty else {
                    return Err(err("expected Result operand for '?'"));
                };
                let (ok_ty, err_ty) = self
                    .checker
                    .types
                    .result_types(result_enum)
                    .ok_or_else(|| err("expected Result operand for '?'"))?;
                let convert_err = if fn_err == err_ty {
                    None
                } else {
                    let iface = self.checker.instantiate_iface(
                        GenericIfaceId(0),
                        vec![MonoArg::Type(err_ty)],
                        self.all_scopes,
                        self.mono_depth,
                        expr.span,
                    )?;
                    let methods = self
                        .checker
                        .require_iface_impl(
                            fn_err,
                            iface,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            self.mono_depth,
                            expr.span,
                        )
                        .map_err(|e| {
                            CompileError::new(
                                expr.span,
                                format!(
                                    "error types must match for '?' or implement From: {}",
                                    e.message
                                ),
                            )
                        })?;
                    Some(methods[0].id)
                };
                Ok(TypedExpr {
                    kind: TypedExprKind::Try {
                        expr: Box::new(value),
                        result_enum,
                        convert_err,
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
                            self.checker.types.type_name(ty)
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
                let pdef = self.checker.types.ptr_def(pid);
                if !pdef.nullable {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot assign `null` to non-nullable pointer `{}`",
                            self.checker.types.type_name(Type::Ptr(pid))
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
                    if consume && self.checker.types.is_move(entry.ty) {
                        if self.in_global_init {
                            return Err(CompileError::new(
                                expr.span,
                                "`move` is not allowed in global initializers",
                            ));
                        }
                        if self.locals[entry.id.0].is_param && !entry.is_move_param {
                            return Err(CompileError::new(
                                expr.span,
                                format!("cannot `move` out of borrowed parameter '{name}'"),
                            ));
                        }
                        self.check_exclusive_borrow(
                            &PlacePath {
                                root: (entry.id, false),
                                steps: Vec::new(),
                            },
                            expr.span,
                            "move",
                        )?;
                        if self.reachable {
                            self.init.mark_moved(entry.id);
                        }
                        return Ok(TypedExpr {
                            kind: TypedExprKind::Move { id: entry.id },
                            ty: entry.ty,
                            span: expr.span,
                        });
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
                if let Some(&(cval, cty)) = self.subst.consts.get(name) {
                    return Ok(TypedExpr {
                        kind: TypedExprKind::IntConst(i64::from(cval)),
                        ty: cty,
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
                if consume && self.checker.types.is_move(entry.ty) {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot move out of global variable '{name}' of non-Copy type `{}`",
                            self.checker.types.type_name(entry.ty)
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
                if self.checker.types.is_move(entry.ty) {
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
                    self.pop_borrow_scope();
                    if let Some(value) = &val_opt {
                        self.validate_escape(
                            &self.expr_origins(value),
                            self.local_scopes.len(),
                            value.span,
                        )?;
                    }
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
            ExprKind::StructLit {
                type_path,
                generics,
                fields,
            } => self.check_struct_lit_expr(type_path, generics, fields, hint, expr.span),
            ExprKind::MemberAccess { target, member } => {
                if let ExprKind::GenericInst {
                    target: gen_target,
                    generics: gen_args,
                } = &target.kind
                {
                    if let Some(tpath) = extract_ast_path(gen_target) {
                        if !self.has_value(&tpath[0]) {
                            let recv_ty = resolve_type(
                                &TypeRef {
                                    is_var: false,
                                    nullable: false,
                                    path: tpath.clone(),
                                    generics: gen_args.clone(),
                                    span: target.span,
                                },
                                ModuleId(self.scope.mod_id),
                                self.all_scopes,
                                self.checker,
                                &self.subst,
                                true,
                                self.mono_depth,
                            )?;
                            if let Type::Enum(eid) = recv_ty {
                                return self.check_enum_variant_ctor(
                                    eid,
                                    &tpath.join("."),
                                    member,
                                    &[],
                                    &[],
                                    expr.span,
                                );
                            }
                            return Err(CompileError::new(
                                expr.span,
                                format!(
                                    "type `{}` has no associated constant '{member}'",
                                    self.checker.types.type_name(recv_ty)
                                ),
                            ));
                        }
                    }
                }
                if let Some(tpath) = extract_ast_path(target) {
                    if !self.has_value(&tpath[0]) {
                        if let Ok(Type::Enum(eid)) = resolve_type_path(
                            &tpath,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            false,
                            expr.span,
                        ) {
                            return self.check_enum_variant_ctor(
                                eid,
                                &tpath.join("."),
                                member,
                                &[],
                                &[],
                                expr.span,
                            );
                        }
                        if let Ok(GenericTypeTemplate::Enum(geid)) = resolve_generic_type_path(
                            &tpath,
                            ModuleId(self.scope.mod_id),
                            self.all_scopes,
                            target.span,
                        ) {
                            if let Some(Type::Enum(heid)) = hint {
                                if self
                                    .checker
                                    .types
                                    .enum_origin(heid)
                                    .is_some_and(|(id, _)| id == geid.0)
                                {
                                    return self.check_enum_variant_ctor(
                                        heid,
                                        &tpath.join("."),
                                        member,
                                        &[],
                                        &[],
                                        expr.span,
                                    );
                                }
                            }
                            return Err(CompileError::new(
                                expr.span,
                                format!(
                                    "cannot infer generic arguments for enum `{}.{member}`; specify `<...>` or provide type context",
                                    tpath.join(".")
                                ),
                            ));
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
                                if consume && self.checker.types.is_move(entry.ty) {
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
                let recv_is_move = matches!(unwrap_parens(target).kind, ExprKind::Move(_));
                let base = if recv_is_move {
                    self.check_expr_consume(target, None)?
                } else {
                    self.check_expr_base(target, None)?
                };
                if let Type::Struct(sid) = base.ty {
                    let sdef = &self.checker.types.structs[sid.0];
                    if let Some((fidx, fdef)) = sdef
                        .fields
                        .iter()
                        .enumerate()
                        .find(|(_, f)| &f.name == member)
                    {
                        if sdef.owner_mod != self.scope.mod_id && !fdef.is_pub {
                            return Err(CompileError::new(
                                expr.span,
                                format!("field '{member}' of struct `{}` is private", sdef.name),
                            ));
                        }
                        if consume && self.checker.types.is_move(fdef.ty) {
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
                        return Ok(out);
                    }
                }
                if check_borrow && !recv_is_move {
                    if let Some(path) = self.extract_path_from_typed_expr(&base) {
                        self.check_shared_borrow(&path, target.span)?;
                    }
                }
                self.check_method_call_on_receiver(
                    target,
                    base,
                    recv_is_move,
                    member,
                    &[],
                    &[],
                    hint,
                    expr.span,
                    false,
                )
            }
            ExprKind::MemberCall {
                target,
                member,
                generics,
                args,
            } => self.check_member_call_expr(target, member, generics, args, hint, expr.span),
            ExprKind::InfixCall { lhs, method, rhs } => self.check_method_call(
                lhs,
                method,
                std::slice::from_ref(rhs.as_ref()),
                &[],
                hint,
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
                                self.checker.types.type_name(inner_typed.ty)
                            ),
                        ));
                    };
                    let pdef = self.checker.types.ptr_def(pid).clone();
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
                    if self.checker.types.is_move(pdef.elem) {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot bitwise-copy non-Copy type `{}` through `*ptr`",
                                self.checker.types.type_name(pdef.elem)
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
                        || matches!(inner_typed.ty, Type::Vec(vid) if self.checker.types.vecs[vid.0].elem.is_numeric());
                    if !ok {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "cannot negate `{}`",
                                self.checker.types.type_name(inner_typed.ty)
                            ),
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
                                self.checker.types.type_name(inner_typed.ty)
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
                        || matches!(inner_typed.ty, Type::Vec(vid) if self.checker.types.vecs[vid.0].elem == Type::Trit);
                    if !ok {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "`~` requires `trit` or `vec<trit, N>`, found `{}`",
                                self.checker.types.type_name(inner_typed.ty)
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
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
                )?;
                let inner_typed = self.check_expr(inner, None)?;
                let from_ty = inner_typed.ty;
                if let (CastKind::As, Type::IfaceView(id, is_var)) = (kind, tgt) {
                    return self.check_iface_cast(inner_typed, id, is_var, expr.span);
                }
                if *kind == CastKind::To
                    && tgt == Type::String
                    && (from_ty.is_numeric() || from_ty == Type::Bool)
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
                        let safe_widen = self.checker.types.can_implicit_widen(from_ty, tgt);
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
                                            self.checker.types.type_name(from_ty),
                                            self.checker.types.type_name(tgt)
                                        ),
                                    ));
                                }
                            } else {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!(
                                        "`as` requires lossless conversion (`{} as {}` changes value or precision; use `to`)",
                                        self.checker.types.type_name(from_ty),
                                        self.checker.types.type_name(tgt)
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
                                    self.checker.types.type_name(from_ty),
                                    self.checker.types.type_name(tgt)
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
                let ExprKind::Ident(name) = &callee.kind else {
                    return Err(CompileError::new(
                        callee.span,
                        "indirect function values are not supported",
                    ));
                };
                self.check_call(name, generics, args, hint, expr.span)
            }
            ExprKind::Spread(_) => Err(CompileError::new(
                expr.span,
                "spread requires a trailing variadic argument position",
            )),
            ExprKind::PrefixCall { callee, arg } => self.check_call(
                callee,
                &[],
                std::slice::from_ref(arg.as_ref()),
                hint,
                expr.span,
            ),
            ExprKind::VecLit(elems) => {
                if elems.is_empty() {
                    let Some(Type::Vec(hvid)) = hint else {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot infer element type for empty vector literal `[]`",
                        ));
                    };
                    let hlen = self.checker.types.vecs[hvid.0].len;
                    if hlen != 0 {
                        return Err(CompileError::new(
                            expr.span,
                            format!(
                                "expected `{}`, found empty vector literal `[]`",
                                self.checker.types.type_name(Type::Vec(hvid))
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
                    Some(Type::Vec(hvid)) => Some(self.checker.types.vecs[hvid.0].elem),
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
                    self.hold_expr_borrows(&ce);
                    checked.push(ce);
                }
                let target_elem =
                    if let Some(eh) = elem_hint {
                        eh
                    } else {
                        let mut common = checked[0].ty;
                        for ce in &checked[1..] {
                            common = self.checker.types.unify_branch(common, ce.ty).ok_or_else(
                                || {
                                    CompileError::new(
                                        ce.span,
                                        format!(
                                            "vector element type `{}` incompatible with `{}`",
                                            self.checker.types.type_name(ce.ty),
                                            self.checker.types.type_name(common)
                                        ),
                                    )
                                },
                            )?;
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
                    .checker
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
                let resolved_len = match len {
                    ConstLenExpr::Literal(n) => *n,
                    ConstLenExpr::Param(name) => self
                        .subst
                        .consts
                        .get(name)
                        .map(|&(v, _)| v)
                        .ok_or_else(|| {
                            CompileError::new(
                                *len_span,
                                format!("unknown const generic length parameter '{name}'"),
                            )
                        })?,
                };
                let elem_hint = match hint {
                    Some(Type::Vec(hvid)) => Some(self.checker.types.vecs[hvid.0].elem),
                    _ => None,
                };
                let val_checked = self.check_expr_ctx(value, elem_hint, resolved_len == 1)?;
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
                if resolved_len > 1 && self.checker.types.is_move(val_final.ty) {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot repeat non-Copy type `{}` in `[val; {resolved_len}]`",
                            self.checker.types.type_name(val_final.ty)
                        ),
                    ));
                }
                if resolved_len > 1
                    && self.checker.types.contains_var_iface_view(val_final.ty)
                    && !Self::is_slice_element(&val_final)
                    && !self
                        .expr_origins(&val_final)
                        .iter()
                        .any(|o| o.from_readonly_slice)
                {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot repeat type `{}` containing a mutable interface view in `[val; {resolved_len}]`",
                            self.checker.types.type_name(val_final.ty)
                        ),
                    ));
                }
                let vid = self
                    .checker
                    .types
                    .intern_vec_checked(val_final.ty, resolved_len)
                    .map_err(|m| CompileError::new(*len_span, m))?;
                Ok(TypedExpr {
                    kind: TypedExprKind::VecRepeat {
                        vec_id: vid,
                        value: Box::new(val_final),
                        len: resolved_len,
                    },
                    ty: Type::Vec(vid),
                    span: expr.span,
                })
            }
            ExprKind::Index { target, index } => {
                let tgt = self.check_expr_base(target, None)?;
                let guard_path =
                    if matches!(tgt.ty, Type::List(_)) || self.checker.types.is_move(tgt.ty) {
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
                            self.checker.types.type_name(idx.ty)
                        ),
                    ));
                }
                let idx_i27 = self.coerce_to(idx, Type::I27, index.span)?;
                let out = match tgt.ty {
                    Type::Vec(vid) => {
                        let vdef = self.checker.types.vecs[vid.0].clone();
                        if consume && self.checker.types.is_move(vdef.elem) {
                            return Err(CompileError::new(
                                expr.span,
                                format!(
                                    "cannot move non-Copy element `{}` out of fixed vector",
                                    self.checker.types.type_name(vdef.elem)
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
                    Type::Slice(id) => {
                        let def = self.checker.types.slice_def(id);
                        if consume && self.checker.types.is_move(def.elem) {
                            return Err(CompileError::new(
                                expr.span,
                                "cannot move an element out of a borrowed variadic slice",
                            ));
                        }
                        TypedExpr {
                            kind: TypedExprKind::SliceIndex {
                                slice: Box::new(tgt),
                                index: Box::new(idx_i27),
                                elem_width_trits: def.elem_width_trits,
                            },
                            ty: def.readonly_elem(),
                            span: expr.span,
                        }
                    }
                    Type::List(lid) => {
                        let ldef = self.checker.types.lists[lid.0].clone();
                        if consume && self.checker.types.is_move(ldef.elem) {
                            return Err(CompileError::new(
                                expr.span,
                                format!(
                                    "cannot move non-Copy element `{}` out of `list`",
                                    self.checker.types.type_name(ldef.elem)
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
                                self.checker.types.type_name(tgt.ty)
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
            ExprKind::StringInterp(parts) => {
                let saved_borrows = self.active_borrows.len();
                let res = (|| -> Result<TypedExpr, CompileError> {
                    let mut pieces: Vec<TypedExpr> = Vec::with_capacity(parts.len());
                    for part in parts {
                        let piece = match part {
                            StringInterpPart::Literal(s, sp) => TypedExpr {
                                kind: TypedExprKind::StringLit(s.as_bytes().to_vec()),
                                ty: Type::String,
                                span: *sp,
                            },
                            StringInterpPart::Expr(e) => {
                                let checked = self.check_expr(e, None)?;
                                let formatted = match checked.ty {
                                    Type::String => checked,
                                    Type::IfaceView(iface_id, _) if iface_id == DISPLAY => {
                                        TypedExpr {
                                            kind: TypedExprKind::IfaceCall {
                                                receiver: Box::new(checked),
                                                iface_id: DISPLAY,
                                                method_idx: 0,
                                                args: Vec::new(),
                                            },
                                            ty: Type::String,
                                            span: e.span,
                                        }
                                    }
                                    other => {
                                        let methods = self.checker.require_iface_impl(
                                            other,
                                            DISPLAY,
                                            ModuleId(self.scope.mod_id),
                                            self.all_scopes,
                                            self.mono_depth,
                                            e.span,
                                        )?;
                                        TypedExpr {
                                            kind: TypedExprKind::Call {
                                                func: methods[0].id,
                                                args: vec![checked],
                                            },
                                            ty: Type::String,
                                            span: e.span,
                                        }
                                    }
                                };
                                self.hold_expr_borrows(&formatted);
                                formatted
                            }
                        };
                        pieces.push(piece);
                    }
                    if pieces.is_empty() {
                        return Ok(TypedExpr {
                            kind: TypedExprKind::StringLit(Vec::new()),
                            ty: Type::String,
                            span: expr.span,
                        });
                    }
                    let mut iter = pieces.into_iter();
                    let first = iter.next().unwrap();
                    let mut acc = if iter.len() == 0
                        && !matches!(
                            first.kind,
                            TypedExprKind::StringLit(_)
                                | TypedExprKind::StringOp { .. }
                                | TypedExprKind::Call { .. }
                                | TypedExprKind::IfaceCall { .. }
                        ) {
                        TypedExpr {
                            kind: TypedExprKind::StringOp {
                                op: StringOp::Clone,
                                args: vec![first],
                            },
                            ty: Type::String,
                            span: expr.span,
                        }
                    } else {
                        first
                    };
                    for piece in iter {
                        let span = acc.span.merge(piece.span);
                        acc = TypedExpr {
                            kind: TypedExprKind::StringOp {
                                op: StringOp::Concat,
                                args: vec![acc, piece],
                            },
                            ty: Type::String,
                            span,
                        };
                    }
                    Ok(acc)
                })();
                self.active_borrows.truncate(saved_borrows);
                res
            }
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
                            self.checker.types.type_name(c.ty)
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
                    .checker
                    .types
                    .unify_branch(then_val.ty, else_val.ty)
                    .ok_or_else(|| {
                        CompileError::new(
                            expr.span,
                            format!(
                                "`if` branch types `{}` and `{}` do not match",
                                self.checker.types.type_name(then_val.ty),
                                self.checker.types.type_name(else_val.ty)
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
            self.pop_borrow_scope();
            return Err(CompileError::new(
                block.span,
                "expression block cannot be empty",
            ));
        }
        if self.in_global_init && len > 1 {
            self.block_owned_stack.pop();
            self.func_scopes.pop();
            self.pop_borrow_scope();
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
                    self.pop_borrow_scope();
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
                    self.pop_borrow_scope();
                    return Err(e);
                }
            },
            other => {
                self.block_owned_stack.pop();
                self.func_scopes.pop();
                self.pop_borrow_scope();
                let _ = other;
                return Err(CompileError::new(
                    block.span,
                    "final item of expression block must be an expression",
                ));
            }
        };
        let owned_locals = self.block_owned_stack.pop().unwrap_or_default();
        self.func_scopes.pop();
        self.pop_borrow_scope();
        self.validate_escape(
            &self.expr_origins(&val_expr),
            self.local_scopes.len(),
            val_expr.span,
        )?;
        Ok((
            TypedBlock {
                owned_locals,
                stmts,
            },
            val_expr,
        ))
    }

    #[inline(never)]
    fn check_struct_lit_expr(
        &mut self,
        type_path: &[String],
        generics: &[TypeArg],
        fields: &[(String, Expr, Span)],
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if generics.is_empty() {
            if let Ok(st_ty) = resolve_type_path(
                type_path,
                ModuleId(self.scope.mod_id),
                self.all_scopes,
                false,
                span,
            ) {
                let Type::Struct(sid) = st_ty else {
                    return Err(CompileError::new(
                        span,
                        format!("`{}` is not a struct type", type_path.join(".")),
                    ));
                };
                let sdef = self.checker.types.structs[sid.0].clone();
                if sdef.owner_mod != self.scope.mod_id {
                    if let Some(priv_field) = sdef.fields.iter().find(|f| !f.is_pub) {
                        return Err(CompileError::new(
                            span,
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
                    self.hold_expr_borrows(&coerced);
                    typed_fields.push((fdef.offset_trits, coerced));
                }
                for fdef in &sdef.fields {
                    if !provided.contains_key(fdef.name.as_str()) {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "missing field '{}' in '{}' literal",
                                fdef.name,
                                type_path.join(".")
                            ),
                        ));
                    }
                }
                return Ok(TypedExpr {
                    kind: TypedExprKind::StructLit {
                        struct_id: sid,
                        fields: typed_fields,
                    },
                    ty: Type::Struct(sid),
                    span,
                });
            }

            let tpl = resolve_generic_type_path(
                type_path,
                ModuleId(self.scope.mod_id),
                self.all_scopes,
                span,
            )?;
            let GenericTypeTemplate::Struct(gsid) = tpl else {
                return Err(CompileError::new(
                    span,
                    format!("`{}` is not a struct type", type_path.join(".")),
                ));
            };
            let (def_mod, st_decl) = self.checker.generic_structs[gsid.0];
            if def_mod.0 != self.scope.mod_id {
                if let Some(priv_field) = st_decl.fields.iter().find(|f| !f.is_pub) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "cannot construct struct `{}` directly because field '{}' is private (use a public constructor)",
                            st_decl.name, priv_field.name
                        ),
                    ));
                }
            }

            let trial_subst = match hint {
                Some(Type::Struct(hsid)) => match self.checker.types.struct_origin(hsid) {
                    Some((orig_id, orig_args)) if orig_id == gsid.0 => {
                        let cloned = orig_args.to_vec();
                        build_subst_from_mono(
                            &st_decl.generics,
                            &cloned,
                            def_mod,
                            self.all_scopes,
                            self.checker,
                        )?
                    }
                    _ => SubstEnv::empty(),
                },
                _ => SubstEnv::empty(),
            };

            let mut seen_names: HashSet<&str> = HashSet::with_capacity(fields.len());
            let mut infer_subst = SubstEnv::empty();
            let mut expandable: HashSet<String> = HashSet::new();
            let mut raw_checked: Vec<(&str, TypedExpr, Span)> = Vec::with_capacity(fields.len());
            for (fname, fexpr, fspan) in fields {
                if !seen_names.insert(fname.as_str()) {
                    return Err(CompileError::new(
                        *fspan,
                        format!(
                            "duplicate field '{fname}' in '{}' literal",
                            type_path.join(".")
                        ),
                    ));
                }
                let Some(fdecl) = st_decl.fields.iter().find(|f| &f.name == fname) else {
                    return Err(CompileError::new(
                        *fspan,
                        format!("struct '{}' has no field '{fname}'", type_path.join(".")),
                    ));
                };
                let f_hint = try_resolve_type_partial(
                    &fdecl.ty,
                    def_mod,
                    self.all_scopes,
                    self.checker,
                    &infer_subst,
                )
                .or_else(|| {
                    try_resolve_type_partial(
                        &fdecl.ty,
                        def_mod,
                        self.all_scopes,
                        self.checker,
                        &trial_subst,
                    )
                });
                let checked = self.check_expr_consume(fexpr, f_hint)?;
                unify_type_ref(
                    &fdecl.ty,
                    checked.ty,
                    def_mod,
                    self.all_scopes,
                    &st_decl.generics,
                    &mut infer_subst,
                    &mut expandable,
                    self.checker,
                    true,
                    *fspan,
                )?;
                self.hold_expr_borrows(&checked);
                raw_checked.push((fname.as_str(), checked, fexpr.span));
            }
            for fdecl in &st_decl.fields {
                if !seen_names.contains(fdecl.name.as_str()) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "missing field '{}' in '{}' literal",
                            fdecl.name,
                            type_path.join(".")
                        ),
                    ));
                }
            }
            for (k, v) in trial_subst.types {
                infer_subst.types.entry(k).or_insert(v);
            }
            for (k, v) in trial_subst.consts {
                infer_subst.consts.entry(k).or_insert(v);
            }
            let mut mono_args = Vec::with_capacity(st_decl.generics.len());
            for gp in &st_decl.generics {
                match gp {
                    GenericParam::Type { name, .. } => {
                        let Some(&ty) = infer_subst.types.get(name) else {
                            return Err(CompileError::new(
                                span,
                                format!(
                                    "cannot infer generic type parameter `{name}` for struct '{}'; specify `<...>` explicitly",
                                    type_path.join(".")
                                ),
                            ));
                        };
                        mono_args.push(MonoArg::Type(ty));
                    }
                    GenericParam::Const { name, .. } => {
                        let Some(&(val, _)) = infer_subst.consts.get(name) else {
                            return Err(CompileError::new(
                                span,
                                format!(
                                    "cannot infer const generic parameter `{name}` for struct '{}'; specify `<...>` explicitly",
                                    type_path.join(".")
                                ),
                            ));
                        };
                        mono_args.push(MonoArg::Const(val));
                    }
                }
            }
            let sid = self.checker.instantiate_struct(
                gsid,
                mono_args,
                self.all_scopes,
                self.mono_depth,
                true,
                span,
            )?;
            let sdef = self.checker.types.structs[sid.0].clone();
            let mut typed_fields = Vec::with_capacity(raw_checked.len());
            for (fname, checked, fspan) in raw_checked {
                let fdef = sdef
                    .fields
                    .iter()
                    .find(|f| f.name == fname)
                    .expect("checked field");
                let coerced = self.coerce_to(checked, fdef.ty, fspan)?;
                self.hold_expr_borrows(&coerced);
                typed_fields.push((fdef.offset_trits, coerced));
            }
            return Ok(TypedExpr {
                kind: TypedExprKind::StructLit {
                    struct_id: sid,
                    fields: typed_fields,
                },
                ty: Type::Struct(sid),
                span,
            });
        }

        let st_ty = resolve_type(
            &TypeRef {
                is_var: false,
                nullable: false,
                path: type_path.to_vec(),
                generics: generics.to_vec(),
                span,
            },
            ModuleId(self.scope.mod_id),
            self.all_scopes,
            self.checker,
            &self.subst,
            true,
            self.mono_depth,
        )?;
        let Type::Struct(sid) = st_ty else {
            return Err(CompileError::new(
                span,
                format!("`{}` is not a struct type", type_path.join(".")),
            ));
        };
        let sdef = self.checker.types.structs[sid.0].clone();
        if sdef.owner_mod != self.scope.mod_id {
            if let Some(priv_field) = sdef.fields.iter().find(|f| !f.is_pub) {
                return Err(CompileError::new(
                    span,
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
            self.hold_expr_borrows(&coerced);
            typed_fields.push((fdef.offset_trits, coerced));
        }
        for fdef in &sdef.fields {
            if !provided.contains_key(fdef.name.as_str()) {
                return Err(CompileError::new(
                    span,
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
            span,
        })
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn check_member_call_expr(
        &mut self,
        target: &Expr,
        member: &str,
        generics: &[TypeArg],
        args: &[Expr],
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if let ExprKind::GenericInst {
            target: gen_target,
            generics: gen_args,
        } = &target.kind
        {
            if matches!(&gen_target.kind, ExprKind::Ident(n) if n == "list") {
                if !generics.is_empty() {
                    return Err(CompileError::new(
                        span,
                        format!("built-in `list<T>.{member}` does not take method-level generic parameters"),
                    ));
                }
                let list_ty = resolve_type(
                    &TypeRef {
                        is_var: false,
                        nullable: false,
                        path: vec!["list".into()],
                        generics: gen_args.clone(),
                        span: target.span,
                    },
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    self.checker,
                    &self.subst,
                    true,
                    self.mono_depth,
                )?;
                let Type::List(lid) = list_ty else {
                    unreachable!("checked list<T> type")
                };
                return match member {
                    "new" => {
                        if !args.is_empty() {
                            return Err(CompileError::new(
                                span,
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
                            span,
                        })
                    }
                    "with_capacity" => {
                        if args.len() != 1 {
                            return Err(CompileError::new(
                                span,
                                "`list<T>.with_capacity(cap)` expects 1 argument",
                            ));
                        }
                        let cap_checked = self.check_expr(&args[0], Some(Type::I27))?;
                        let cap_i27 = self.coerce_to(cap_checked, Type::I27, args[0].span)?;
                        let err_ty = Type::Struct(self.checker.types.error_struct);
                        let res_eid = self.checker.types.intern_result(Type::List(lid), err_ty);
                        Ok(TypedExpr {
                            kind: TypedExprKind::ListOp {
                                op: ListOp::WithCapacity,
                                list_id: lid,
                                args: vec![cap_i27],
                            },
                            ty: Type::Enum(res_eid),
                            span,
                        })
                    }
                    _ => Err(CompileError::new(
                        span,
                        format!("`list<T>` has no static constructor '{member}'"),
                    )),
                };
            }

            if let Some(tpath) = extract_ast_path(gen_target) {
                if !self.has_value(&tpath[0]) {
                    let recv_ty = resolve_type(
                        &TypeRef {
                            is_var: false,
                            nullable: false,
                            path: tpath.clone(),
                            generics: gen_args.clone(),
                            span: target.span,
                        },
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.checker,
                        &self.subst,
                        true,
                        self.mono_depth,
                    )?;
                    let tname = tpath.join(".");
                    if let Some(result) = self.call_generic_iface_method(
                        recv_ty, member, None, args, generics, hint, span,
                    )? {
                        return Ok(result);
                    }
                    if let Some(sig) = self.checker.find_impl_method(
                        recv_ty,
                        member,
                        true,
                        args.len(),
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.mono_depth,
                        span,
                    )? {
                        if !generics.is_empty() {
                            return Err(CompileError::new(
                                span,
                                format!("associated function '{member}' is not generic"),
                            ));
                        }
                        let args = args.iter().collect::<Vec<_>>();
                        return self.check_call_with_args(&sig, member, &args, None, span);
                    }
                    if let Type::Struct(sid) = recv_ty {
                        if let Some((gsid_idx, struct_args_ref)) =
                            self.checker.types.struct_origin(sid)
                        {
                            let gsid = GenericStructId(gsid_idx);
                            let struct_args = struct_args_ref.to_vec();
                            let (def_mod, st_decl) = self.checker.generic_structs[gsid.0];
                            if let Some((m_idx, mdecl)) = st_decl
                                .methods
                                .iter()
                                .enumerate()
                                .find(|(_, m)| m.name == member)
                            {
                                if mdecl.self_param.is_some() {
                                    return Err(CompileError::new(
                                        span,
                                        format!(
                                            "method `{tname}.{member}` expects a receiver value (`self`)"
                                        ),
                                    ));
                                }
                                if def_mod.0 != self.scope.mod_id && !mdecl.is_pub {
                                    return Err(CompileError::new(
                                        span,
                                        format!(
                                            "associated function `{tname}.{member}` is private (requires `pub`)"
                                        ),
                                    ));
                                }
                                let pre_subst = build_subst_from_mono(
                                    &st_decl.generics,
                                    &struct_args,
                                    def_mod,
                                    self.all_scopes,
                                    self.checker,
                                )?;
                                let all_scopes = self.all_scopes;
                                let mono_depth = self.mono_depth;
                                let arg_refs: Vec<&Expr> = args.iter().collect();
                                return self.check_generic_call_inferred(
                                    &format!("{tname}.{member}"),
                                    def_mod,
                                    &mdecl.generics,
                                    None,
                                    &mdecl.params,
                                    &mdecl.return_type,
                                    pre_subst,
                                    generics,
                                    &arg_refs,
                                    None,
                                    hint,
                                    span,
                                    |checker, method_args, sp| {
                                        checker.instantiate_struct_method(
                                            gsid,
                                            m_idx,
                                            &struct_args,
                                            method_args,
                                            sid,
                                            all_scopes,
                                            mono_depth,
                                            sp,
                                        )
                                    },
                                );
                            }
                        }
                    }
                    if let Some(sig) = self
                        .checker
                        .static_methods
                        .get(&(recv_ty, member.to_string()))
                        .cloned()
                    {
                        if !generics.is_empty() {
                            return Err(CompileError::new(
                                span,
                                format!("associated function `{tname}.{member}` is not generic"),
                            ));
                        }
                        if sig.owner_mod != self.scope.mod_id && !sig.is_pub {
                            return Err(CompileError::new(
                                span,
                                format!(
                                    "associated function `{tname}.{member}` is private (requires `pub`)"
                                ),
                            ));
                        }
                        let arg_refs: Vec<&Expr> = args.iter().collect();
                        return self.check_call_with_args(
                            &sig,
                            &format!("{tname}.{member}"),
                            &arg_refs,
                            None,
                            span,
                        );
                    }
                    if let Type::Enum(eid) = recv_ty {
                        return self
                            .check_enum_variant_ctor(eid, &tname, member, generics, args, span);
                    }
                    return Err(CompileError::new(
                        span,
                        format!("type `{tname}` has no associated function '{member}'"),
                    ));
                }
            }
        }
        if let Some(tpath) = extract_ast_path(target) {
            if !self.has_value(&tpath[0]) {
                if tpath == ["string"] && member == "from_raw_parts" {
                    if !generics.is_empty() {
                        return Err(CompileError::new(
                            span,
                            "`string.from_raw_parts` is not generic",
                        ));
                    }
                    if !self.in_unsafe || args.len() != 3 {
                        return Err(CompileError::new(
                            span,
                            "string.from_raw_parts requires three i27 arguments inside unsafe",
                        ));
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
                        span,
                    });
                }

                let recv_ty = if tpath.len() == 1 {
                    self.subst.types.get(&tpath[0]).copied()
                } else {
                    None
                };
                if let Some(recv_ty) = recv_ty.or_else(|| {
                    resolve_type_path(
                        &tpath,
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        true,
                        span,
                    )
                    .ok()
                }) {
                    let tname = tpath.join(".");
                    if let Some(result) = self.call_generic_iface_method(
                        recv_ty, member, None, args, generics, hint, span,
                    )? {
                        return Ok(result);
                    }
                    if let Some(sig) = self.checker.find_impl_method(
                        recv_ty,
                        member,
                        true,
                        args.len(),
                        ModuleId(self.scope.mod_id),
                        self.all_scopes,
                        self.mono_depth,
                        span,
                    )? {
                        if !generics.is_empty() {
                            return Err(CompileError::new(
                                span,
                                format!("associated function '{member}' is not generic"),
                            ));
                        }
                        let args = args.iter().collect::<Vec<_>>();
                        return self.check_call_with_args(&sig, member, &args, None, span);
                    }
                    if let Some(sig) = self
                        .checker
                        .static_methods
                        .get(&(recv_ty, member.to_string()))
                        .cloned()
                    {
                        if !generics.is_empty() {
                            return Err(CompileError::new(
                                span,
                                format!("associated function `{tname}.{member}` is not generic"),
                            ));
                        }
                        if sig.owner_mod != self.scope.mod_id && !sig.is_pub {
                            return Err(CompileError::new(
                                span,
                                format!(
                                    "associated function `{tname}.{member}` is private (requires `pub`)"
                                ),
                            ));
                        }
                        let arg_refs: Vec<&Expr> = args.iter().collect();
                        return self.check_call_with_args(
                            &sig,
                            &format!("{tname}.{member}"),
                            &arg_refs,
                            None,
                            span,
                        );
                    }
                    if let Type::Struct(sid) = recv_ty {
                        if let Some(&m_idx) = self
                            .checker
                            .concrete_generic_methods
                            .get(&(sid, member.to_string()))
                        {
                            let (def_mod, st_decl) = self.checker.concrete_struct_decls[&sid];
                            let mdecl = &st_decl.methods[m_idx];
                            if mdecl.self_param.is_some() {
                                return Err(CompileError::new(
                                    span,
                                    format!(
                                        "method `{tname}.{member}` expects a receiver value (`self`)"
                                    ),
                                ));
                            }
                            if def_mod.0 != self.scope.mod_id && !mdecl.is_pub {
                                return Err(CompileError::new(
                                    span,
                                    format!(
                                        "associated function `{tname}.{member}` is private (requires `pub`)"
                                    ),
                                ));
                            }
                            let all_scopes = self.all_scopes;
                            let mono_depth = self.mono_depth;
                            let arg_refs: Vec<&Expr> = args.iter().collect();
                            return self.check_generic_call_inferred(
                                &format!("{tname}.{member}"),
                                def_mod,
                                &mdecl.generics,
                                None,
                                &mdecl.params,
                                &mdecl.return_type,
                                SubstEnv::empty(),
                                generics,
                                &arg_refs,
                                None,
                                hint,
                                span,
                                |checker, method_args, sp| {
                                    checker.instantiate_concrete_struct_method(
                                        sid,
                                        m_idx,
                                        method_args,
                                        all_scopes,
                                        mono_depth,
                                        sp,
                                    )
                                },
                            );
                        }
                    }
                    if let Type::Enum(eid) = recv_ty {
                        return self
                            .check_enum_variant_ctor(eid, &tname, member, generics, args, span);
                    }
                    return Err(CompileError::new(
                        span,
                        format!("type `{tname}` has no associated function '{member}'"),
                    ));
                }

                if let Ok(tpl) = resolve_generic_type_path(
                    &tpath,
                    ModuleId(self.scope.mod_id),
                    self.all_scopes,
                    target.span,
                ) {
                    let tname = tpath.join(".");
                    match tpl {
                        GenericTypeTemplate::Interface(_) => {
                            return Err(CompileError::new(
                                span,
                                "associated functions require a concrete implementing type",
                            ))
                        }
                        GenericTypeTemplate::Struct(gsid) => {
                            let (def_mod, st_decl) = self.checker.generic_structs[gsid.0];
                            let Some((m_idx, mdecl)) = st_decl
                                .methods
                                .iter()
                                .enumerate()
                                .find(|(_, m)| m.name == member)
                            else {
                                return Err(CompileError::new(
                                    span,
                                    format!("type `{tname}` has no associated function '{member}'"),
                                ));
                            };
                            if mdecl.self_param.is_some() {
                                return Err(CompileError::new(
                                    span,
                                    format!(
                                        "method `{tname}.{member}` expects a receiver value (`self`)"
                                    ),
                                ));
                            }
                            if def_mod.0 != self.scope.mod_id && !mdecl.is_pub {
                                return Err(CompileError::new(
                                    span,
                                    format!(
                                        "associated function `{tname}.{member}` is private (requires `pub`)"
                                    ),
                                ));
                            }
                            if !generics.is_empty() {
                                return Err(CompileError::new(
                                    span,
                                    format!("specify generic arguments on `{tname}<...>.{member}`"),
                                ));
                            }
                            let mut all_params = st_decl.generics.clone();
                            all_params.extend(mdecl.generics.clone());
                            let split_at = st_decl.generics.len();
                            let all_scopes = self.all_scopes;
                            let mono_depth = self.mono_depth;
                            let arg_refs: Vec<&Expr> = args.iter().collect();
                            return self.check_generic_call_inferred(
                                &format!("{tname}.{member}"),
                                def_mod,
                                &all_params,
                                None,
                                &mdecl.params,
                                &mdecl.return_type,
                                SubstEnv::empty(),
                                &[],
                                &arg_refs,
                                None,
                                hint,
                                span,
                                |checker, combined_args, sp| {
                                    let s_args = combined_args[..split_at].to_vec();
                                    let m_args = &combined_args[split_at..];
                                    let sid = checker.instantiate_struct(
                                        gsid,
                                        s_args.clone(),
                                        all_scopes,
                                        mono_depth,
                                        true,
                                        sp,
                                    )?;
                                    checker.instantiate_struct_method(
                                        gsid,
                                        m_idx,
                                        &s_args,
                                        m_args.to_vec(),
                                        sid,
                                        all_scopes,
                                        mono_depth,
                                        sp,
                                    )
                                },
                            );
                        }
                        GenericTypeTemplate::Enum(geid) => {
                            if !generics.is_empty() {
                                return Err(CompileError::new(
                                    span,
                                    format!("specify generic arguments on `{tname}<...>.{member}`"),
                                ));
                            }
                            let (def_mod, edecl) = self.checker.generic_enums[geid.0];
                            let Some((vidx, vdecl)) = edecl
                                .variants
                                .iter()
                                .enumerate()
                                .find(|(_, v)| v.name == member)
                            else {
                                return Err(CompileError::new(
                                    span,
                                    format!("enum '{tname}' has no variant '{member}'"),
                                ));
                            };
                            if args.len() != vdecl.fields.len() {
                                return Err(CompileError::new(
                                    span,
                                    format!(
                                        "variant '{tname}.{member}' expects {} argument(s), found {}",
                                        vdecl.fields.len(),
                                        args.len()
                                    ),
                                ));
                            }
                            let trial_subst = match hint {
                                Some(Type::Enum(heid)) => {
                                    match self.checker.types.enum_origin(heid) {
                                        Some((orig_id, orig_args)) if orig_id == geid.0 => {
                                            let cloned = orig_args.to_vec();
                                            build_subst_from_mono(
                                                &edecl.generics,
                                                &cloned,
                                                def_mod,
                                                self.all_scopes,
                                                self.checker,
                                            )?
                                        }
                                        _ => SubstEnv::empty(),
                                    }
                                }
                                _ => SubstEnv::empty(),
                            };
                            let mut infer_subst = SubstEnv::empty();
                            let mut expandable = HashSet::new();
                            let mut raw_checked = Vec::with_capacity(args.len());
                            for (a, fdecl) in args.iter().zip(&vdecl.fields) {
                                let f_hint = try_resolve_type_partial(
                                    &fdecl.ty,
                                    def_mod,
                                    self.all_scopes,
                                    self.checker,
                                    &infer_subst,
                                )
                                .or_else(|| {
                                    try_resolve_type_partial(
                                        &fdecl.ty,
                                        def_mod,
                                        self.all_scopes,
                                        self.checker,
                                        &trial_subst,
                                    )
                                });
                                let checked = self.check_expr_consume(a, f_hint)?;
                                unify_type_ref(
                                    &fdecl.ty,
                                    checked.ty,
                                    def_mod,
                                    self.all_scopes,
                                    &edecl.generics,
                                    &mut infer_subst,
                                    &mut expandable,
                                    self.checker,
                                    true,
                                    a.span,
                                )?;
                                self.hold_expr_borrows(&checked);
                                raw_checked.push((checked, a.span));
                            }
                            for (k, v) in trial_subst.types {
                                infer_subst.types.entry(k).or_insert(v);
                            }
                            for (k, v) in trial_subst.consts {
                                infer_subst.consts.entry(k).or_insert(v);
                            }
                            let mut mono_args = Vec::with_capacity(edecl.generics.len());
                            for gp in &edecl.generics {
                                match gp {
                                    GenericParam::Type { name, .. } => {
                                        let Some(&ty) = infer_subst.types.get(name) else {
                                            return Err(CompileError::new(
                                                span,
                                                format!(
                                                    "cannot infer generic type parameter `{name}` for `{tname}.{member}`; specify `{tname}<...>.{member}` explicitly"
                                                ),
                                            ));
                                        };
                                        mono_args.push(MonoArg::Type(ty));
                                    }
                                    GenericParam::Const { name, .. } => {
                                        let Some(&(val, _)) = infer_subst.consts.get(name) else {
                                            return Err(CompileError::new(
                                                span,
                                                format!(
                                                    "cannot infer const generic parameter `{name}` for `{tname}.{member}`; specify `{tname}<...>.{member}` explicitly"
                                                ),
                                            ));
                                        };
                                        mono_args.push(MonoArg::Const(val));
                                    }
                                }
                            }
                            let eid = self.checker.instantiate_enum(
                                geid,
                                mono_args,
                                self.all_scopes,
                                self.mono_depth,
                                true,
                                span,
                            )?;
                            let vdef = self.checker.types.enums[eid.0].variants[vidx].clone();
                            let mut typed_args = Vec::with_capacity(raw_checked.len());
                            for ((checked, aspan), fdef) in
                                raw_checked.into_iter().zip(&vdef.fields)
                            {
                                let coerced = self.coerce_to(checked, fdef.ty, aspan)?;
                                self.hold_expr_borrows(&coerced);
                                typed_args.push((fdef.offset_trits, coerced));
                            }
                            return Ok(TypedExpr {
                                kind: TypedExprKind::EnumConstruct {
                                    enum_id: eid,
                                    variant_idx: vidx,
                                    args: typed_args,
                                },
                                ty: Type::Enum(eid),
                                span,
                            });
                        }
                    }
                }

                if let Ok(mid) = resolve_module_path(self.scope, self.all_scopes, &tpath, span) {
                    let tscope = &self.all_scopes[mid.0];
                    if generics.is_empty() {
                        if let Some(fb) = tscope.export_funcs.get(member) {
                            let sig = fb.resolve(span)?;
                            let arg_refs: Vec<&Expr> = args.iter().collect();
                            return self.check_call_with_args(
                                &sig,
                                &format!("{}.{member}", tpath.join(".")),
                                &arg_refs,
                                None,
                                span,
                            );
                        }
                    } else if tscope.export_funcs.contains_key(member) {
                        return Err(CompileError::new(
                            span,
                            format!("function `{}.{member}` is not generic", tpath.join(".")),
                        ));
                    }
                    if let Some(gfb) = tscope.export_generic_funcs.get(member) {
                        let gfid = gfb.resolve(span)?;
                        let (def_mod, fdecl) = self.checker.generic_funcs[gfid.0];
                        let all_scopes = self.all_scopes;
                        let mono_depth = self.mono_depth;
                        let arg_refs: Vec<&Expr> = args.iter().collect();
                        return self.check_generic_call_inferred(
                            &format!("{}.{member}", tpath.join(".")),
                            def_mod,
                            &fdecl.generics,
                            None,
                            &fdecl.params,
                            &fdecl.return_type,
                            SubstEnv::empty(),
                            generics,
                            &arg_refs,
                            None,
                            hint,
                            span,
                            |checker, mono_args, sp| {
                                checker.instantiate_top_func(
                                    gfid, mono_args, all_scopes, mono_depth, sp,
                                )
                            },
                        );
                    }
                    let msg = if tscope.own_funcs.contains_key(member)
                        || tscope.own_generic_funcs.contains_key(member)
                    {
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
                    return Err(CompileError::new(span, msg));
                }
            }
        }
        self.check_method_call(target, member, args, generics, hint, span, false)
    }

    #[inline(never)]
    fn check_call(
        &mut self,
        name: &str,
        generics: &[TypeArg],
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
            if !generics.is_empty() {
                return Err(CompileError::new(
                    span,
                    format!("function '{name}' is not generic"),
                ));
            }
            let arg_refs: Vec<&Expr> = args.iter().collect();
            return self.check_call_with_args(&sig, name, &arg_refs, None, span);
        }
        if let Some(gfid) = self.lookup_generic_func(name, span)? {
            let (def_mod, fdecl) = self.checker.generic_funcs[gfid.0];
            let all_scopes = self.all_scopes;
            let mono_depth = self.mono_depth;
            let arg_refs: Vec<&Expr> = args.iter().collect();
            return self.check_generic_call_inferred(
                name,
                def_mod,
                &fdecl.generics,
                None,
                &fdecl.params,
                &fdecl.return_type,
                SubstEnv::empty(),
                generics,
                &arg_refs,
                None,
                hint,
                span,
                |checker, mono_args, sp| {
                    checker.instantiate_top_func(gfid, mono_args, all_scopes, mono_depth, sp)
                },
            );
        }
        if name == "select3" {
            if !generics.is_empty() {
                return Err(CompileError::new(span, "`select3` is not generic"));
            }
            return self.check_select3_builtin(args, hint, span);
        }
        if name == "ptr_of" || name == "var_ptr_of" {
            if !generics.is_empty() {
                return Err(CompileError::new(span, format!("`{name}` is not generic")));
            }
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
        let (place, path_opt, is_fully_var, can_mutate_interior, label_name) =
            self.resolve_assign_place(&target)?;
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
        let ptr_mut_ok = if place.steps.is_empty() {
            is_fully_var
        } else {
            can_mutate_interior
        };
        if is_var && !ptr_mut_ok {
            return Err(CompileError::new(
                arg.span,
                "cannot take mutable `var_ptr_of` to immutable `val` variable or field",
            ));
        }
        if matches!(place.ty, Type::Slice(_)) {
            return Err(CompileError::new(
                span,
                "cannot take the address of a borrowed variadic slice",
            ));
        }
        let pid = self.checker.types.intern_ptr(place.ty, is_var, false);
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
                    self.checker.types.type_name(mask.ty)
                ),
            ));
        };
        let mdef = self.checker.types.vecs[mvid.0].clone();
        if mdef.elem != Type::Trit {
            return Err(CompileError::new(
                args[0].span,
                format!(
                    "`select3` mask must have element type `trit`, found `{}`",
                    self.checker.types.type_name(mask.ty)
                ),
            ));
        }
        let cand_hint = match hint {
            Some(Type::Vec(hvid)) if self.checker.types.vecs[hvid.0].len == mdef.len => {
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
                    self.checker.types.type_name(neg.ty)
                ),
            ));
        };
        if self.checker.types.vecs[vid.0].len != mdef.len {
            return Err(CompileError::new(
                args[1].span,
                format!(
                    "`select3` length mismatch: mask has length {}, found `{}`",
                    mdef.len,
                    self.checker.types.type_name(neg.ty)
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
                    self.checker.types.type_name(neg.ty),
                    self.checker.types.type_name(zero.ty)
                ),
            ));
        }
        if pos.ty != neg.ty {
            return Err(CompileError::new(
                args[3].span,
                format!(
                    "`select3` fourth candidate type mismatch: expected `{}`, found `{}`",
                    self.checker.types.type_name(neg.ty),
                    self.checker.types.type_name(pos.ty)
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
                        self.checker.types.type_name(lt.ty),
                        self.checker.types.type_name(rt.ty)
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
                    let pd = self.checker.types.ptrs[pid.0].clone();
                    Some(Type::Ptr(
                        self.checker.types.intern_ptr(pd.elem, pd.is_var, true),
                    ))
                }
                other => Some(other),
            };
            let l = self.check_expr(lhs, null_hint)?;
            (l, r)
        } else if !matches!(lhs.kind, ExprKind::NullLit) && matches!(rhs.kind, ExprKind::NullLit) {
            let l = self.check_expr(lhs, None)?;
            let null_hint = match l.ty {
                Type::Ptr(pid) => {
                    let pd = self.checker.types.ptrs[pid.0].clone();
                    Some(Type::Ptr(
                        self.checker.types.intern_ptr(pd.elem, pd.is_var, true),
                    ))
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
                                self.checker.types.type_name(lt.ty),
                                self.checker.types.type_name(rt.ty)
                            ),
                        ));
                    }
                    let elem = self.checker.types.vecs[lv.0].elem;
                    if !elem.is_numeric() {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "arithmetic operator requires numeric vector elements, found `{}`",
                                self.checker.types.type_name(lt.ty)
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
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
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
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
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
                    let pd1 = &self.checker.types.ptrs[p1.0];
                    let pd2 = &self.checker.types.ptrs[p2.0];
                    if pd1.elem != pd2.elem {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "cannot compare pointers of different pointee types `{}` and `{}`",
                                self.checker.types.type_name(lt.ty),
                                self.checker.types.type_name(rt.ty)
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
                    if e1 == e2 && self.checker.types.is_unit_only_enum(e1) {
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
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
                        ),
                    ));
                }
                if (lt.ty == Type::Bool) != (rt.ty == Type::Bool) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`bool` cannot be compared with `{}` (strict `bool != trit` isolation)",
                            if lt.ty == Type::Bool {
                                self.checker.types.type_name(rt.ty)
                            } else {
                                self.checker.types.type_name(lt.ty)
                            }
                        ),
                    ));
                }
                let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
                    CompileError::new(
                        span,
                        format!(
                            "cannot compare `{}` and `{}`",
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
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
                    if lv == rv && self.checker.types.vecs[lv.0].elem == Type::Trit {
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
                            self.checker.types.type_name(lt.ty),
                            self.checker.types.type_name(rt.ty)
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
            self.check_view_copy(&expr)?;
            return Ok(expr);
        }
        if self.checker.types.can_implicit_widen(expr.ty, target) {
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
                self.checker.types.type_name(target),
                self.checker.types.type_name(expr.ty)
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
                    self.checker.types.type_name(ty)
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
    iface_calls: Vec<(crate::types::IfaceId, usize)>,
    iface_global_args: Vec<(IfaceId, usize, usize, VarId, Span)>,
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
        | TypedExprKind::SliceIndex { slice: base, .. }
        | TypedExprKind::ListIndex { target: base, .. } => extract_global_root(base),
        _ => None,
    }
}

fn visit_argument_globals(arg: &TypedExpr, mut visit: impl FnMut(VarId, Span)) {
    match &arg.kind {
        TypedExprKind::SpreadSlice { source, .. } => {
            if let Some(id) = extract_global_root(source) {
                visit(id, arg.span);
            }
        }
        TypedExprKind::MakeSlice { elems, .. } => {
            for elem in elems.iter().filter(|e| e.ty.is_composite()) {
                if let Some(id) = extract_global_root(elem) {
                    visit(id, elem.span);
                }
            }
        }
        _ => {
            if let Some(id) = extract_global_root(arg) {
                visit(id, arg.span);
            }
        }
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
        TypedExprKind::SpreadSlice { source, .. } | TypedExprKind::SliceLen { slice: source } => {
            collect_expr_globals(source, funcs, out)
        }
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
        TypedExprKind::Try {
            expr, convert_err, ..
        } => {
            out.direct_callees.extend(convert_err);
            collect_expr_globals(expr, funcs, out);
        }
        TypedExprKind::IfaceCall {
            receiver,
            iface_id,
            method_idx,
            args,
        } => {
            out.iface_calls.push((*iface_id, *method_idx));
            collect_expr_globals(receiver, funcs, out);
            for (index, arg) in args.iter().enumerate() {
                visit_argument_globals(arg, |id, span| {
                    out.direct_reads.insert(id);
                    out.iface_global_args
                        .push((*iface_id, *method_idx, index, id, span));
                });
                collect_expr_globals(arg, funcs, out);
            }
        }
        TypedExprKind::MakeIfaceView {
            expr: base, is_var, ..
        } => {
            if *is_var {
                out.direct_writes.extend(extract_global_root(base));
            }
            collect_expr_globals(base, funcs, out);
        }
        TypedExprKind::FieldAccess { base, .. }
        | TypedExprKind::Unary { expr: base, .. }
        | TypedExprKind::Cast { expr: base, .. }
        | TypedExprKind::VecRepeat { value: base, .. }
        | TypedExprKind::VecSum { vec: base, .. }
        | TypedExprKind::VecLen { vec: base, .. } => {
            collect_expr_globals(base, funcs, out);
        }
        TypedExprKind::ListOp { op, args, .. } => {
            if matches!(
                op,
                ListOp::Push | ListOp::TryPush | ListOp::Clear | ListOp::Pop
            ) {
                out.direct_writes.extend(extract_global_root(&args[0]));
            }
            for arg in args {
                collect_expr_globals(arg, funcs, out);
            }
        }
        TypedExprKind::MakeSlice { elems, .. }
        | TypedExprKind::StringOp { args: elems, .. }
        | TypedExprKind::VecLit { elems, .. } => {
            for e in elems {
                collect_expr_globals(e, funcs, out);
            }
        }
        TypedExprKind::Index { target, index, .. }
        | TypedExprKind::SliceIndex {
            slice: target,
            index,
            ..
        }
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
                if pvar.is_var || pvar.ty.is_composite() || matches!(pvar.ty, Type::Slice(_)) {
                    visit_argument_globals(arg, |gid, span| {
                        out.direct_reads.insert(gid);
                        if pvar.is_var {
                            out.direct_writes.insert(gid);
                        }
                        out.borrow_sites.push((*callee_id, gid, pvar.is_var, span));
                    });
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
    types: &TypeRegistry,
    global_views: GlobalViewChecks,
) -> Result<(), CompileError> {
    let n = funcs.len();
    let mut summaries: Vec<FuncGlobalSummary> = Vec::with_capacity(n);
    for f in funcs {
        let mut s = FuncGlobalSummary::default();
        collect_block_globals(&f.body, funcs, &mut s);
        for &(iface, slot, index, id, span) in &s.iface_global_args {
            let (mode, ty) = types.ifaces[iface.0].methods[slot].params[index];
            let mutable = mode == ParamMode::Var;
            if mutable {
                s.direct_writes.insert(id);
            }
            if mutable || ty.is_composite() || matches!(ty, Type::Slice(_)) {
                s.borrow_sites.extend(
                    BorrowCall::Dynamic(iface, slot)
                        .targets(types)
                        .map(|callee| (callee, id, mutable, span)),
                );
            }
        }
        for (iface, slot) in &s.iface_calls {
            s.direct_callees
                .extend(BorrowCall::Dynamic(*iface, *slot).targets(types));
        }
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

    global_views.verify(funcs.len(), types, globals, &trans_reads, &trans_writes)
}
