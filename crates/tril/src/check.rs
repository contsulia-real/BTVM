//! Name resolution, multi-module visibility, ownership/move/drop, borrow checking, pointers & asm.

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

mod borrows;
use borrows::{BorrowFacts, ExprBorrows};

mod closure;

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
use crate::module::{LoadedGraph, LoadedModule, ModuleId, PackageId, ResolvedUseKind};
use crate::span::Span;
use crate::types::{
    EnumDef, EnumId, EnumVariantDef, FieldDef, FuncTypeId, IfaceId, ListId, MonoArg, StructDef,
    StructId, Type, TypeRegistry, VecId,
};
use interfaces::*;
mod calls;
mod expr;
mod global_borrows;
mod graph;
mod inference;
mod mono;
mod stmt;
mod types_resolve;
use expr::{extract_ast_path, extract_const_vec_index, parse_bt_digits, stmt_span, unwrap_parens};
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompileKind {
    Bin,
    Lib,
    Dyna,
}

use global_borrows::verify_global_borrow_exclusivity;
pub use graph::{check_loaded_graph, check_loaded_graph_with_kind};
use types_resolve::*;

#[derive(Clone)]
struct VarEntry {
    id: VarId,
    ty: Type,
    is_var: bool,
    is_global: bool,
    is_move_param: bool,
    decl_span: Span,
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
    span: Span,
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
            .retain(|path, _| path.root.1 || path.root.0.0 < limit);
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
struct TypeAliasId(usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum GenericTypeTemplate {
    Interface(GenericIfaceId),
    Struct(GenericStructId),
    Enum(GenericEnumId),
    TypeAlias(TypeAliasId),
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

#[derive(Clone, Copy)]
enum PendingBodyKind<'a> {
    Func(&'a FuncDecl),
    IfaceDefault(&'a InterfaceMethodSig),
}

#[derive(Clone)]
struct PendingMonoBody<'a> {
    mod_id: ModuleId,
    id: FuncId,
    sig: FuncSig,
    kind: PendingBodyKind<'a>,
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
            pkg_id: PackageId(0),
            path: Vec::new(),
            display_name: "<entry>".to_string(),
            file_path: "<entry>".to_string(),
            source: String::new(),
            program: program.clone(),
            imports: Vec::new(),
        }],
        topo_order: vec![ModuleId(0)],
        entry_id: ModuleId(0),
        tlib_archives: Vec::new(),
    };
    check_loaded_graph(&graph)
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
    type_aliases: Vec<(ModuleId, &'ast TypeAliasDecl)>,
    func_thunks: HashMap<FuncId, FuncId>,
    struct_mono_cache: HashMap<(GenericStructId, Vec<MonoArg>), StructId>,
    enum_mono_cache: HashMap<(GenericEnumId, Vec<MonoArg>), EnumId>,
    func_mono_cache: HashMap<FuncMonoKey, FuncSig>,
    #[allow(clippy::type_complexity)]
    list_hof_cache: HashMap<(ListId, &'static str, Option<Type>, Option<FuncTypeId>), FuncSig>,
    std_option_enum: Option<GenericEnumId>,
    mono_worklist: VecDeque<PendingMonoBody<'ast>>,
    instantiating_types: usize,
    pending_layout_structs: Vec<(StructId, Span)>,
    pending_layout_enums: Vec<(EnumId, Span)>,
    pending_layout_lists: Vec<(ListId, Span)>,
    pending_layout_vecs: Vec<(VecId, Span)>,
    layout_state: HashMap<(bool, usize), VisitState>,
    module_sources: Vec<(String, String)>,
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
    var_decl_spans: HashMap<VarId, Span>,
    move_spans: HashMap<VarId, Span>,
    mutated_locals: std::cell::RefCell<HashSet<VarId>>,
}

impl<'a, 'ast> FnChecker<'a, 'ast> {
    fn attach_borrow_note(&self, err: CompileError, borrow: &ActiveBorrow) -> CompileError {
        if borrow.span.line > 0 {
            err.with_note(
                borrow.span,
                format!("previous borrow ({}) started here", borrow.reason),
            )
        } else {
            err
        }
    }

    fn attach_move_note(&self, err: CompileError, id: VarId, name: &str) -> CompileError {
        if let Some(&move_span) = self.move_spans.get(&id) {
            err.with_note(move_span, format!("value '{name}' was moved here"))
        } else {
            err
        }
    }

    fn check_shared_borrow(&self, path: &PlacePath, span: Span) -> Result<(), CompileError> {
        self.check_live_view_borrows(path, false, span, "read")?;
        self.record_global_access(path, false, span);
        for b in &self.active_borrows {
            if b.exclusive && matches!(&b.source, ActiveSource::Place(p) if paths_overlap(p, path))
            {
                return Err(self.attach_borrow_note(
                    CompileError::new(
                        span,
                        format!(
                            "cannot read place while it is exclusively borrowed by {}",
                            b.reason
                        ),
                    ),
                    b,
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
        if !path.root.1 {
            self.mutated_locals.borrow_mut().insert(path.root.0);
        }
        self.check_live_view_borrows(path, true, span, action)?;
        self.record_global_access(path, true, span);
        for b in &self.active_borrows {
            if matches!(&b.source, ActiveSource::Place(p) if paths_overlap(p, path)) {
                return Err(self.attach_borrow_note(
                    CompileError::new(
                        span,
                        format!("cannot {action} place while it is borrowed by {}", b.reason),
                    ),
                    b,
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
                span,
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
        for &tk in &keys {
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
        if out.is_empty()
            && let Type::Enum(eid) = recv_ty
            && let Some((geid, _)) = self.checker.types.enum_origin(eid)
        {
            let owner_mod = self.checker.types.enums[eid.0].owner_mod;
            if let Some(owner_scope) = self.all_scopes.get(owner_mod)
                && let Some(binding) = owner_scope.export_generic_exts.get(&(
                    ExtTargetKey::GenericEnum(GenericEnumId(geid)),
                    method.to_string(),
                ))
            {
                let geid = binding.resolve(span)?;
                if !out.contains(&geid) {
                    out.push(geid);
                }
            }
        }
        Ok(out)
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
}
