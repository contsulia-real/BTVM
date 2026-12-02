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
use crate::module::{LoadedGraph, LoadedModule, ModuleId, PackageId, ResolvedUseKind};
use crate::span::Span;
use crate::types::{
    EnumDef, EnumId, EnumVariantDef, FieldDef, IfaceId, ListId, MonoArg, StructDef, StructId, Type,
    TypeRegistry, VecId,
};
use interfaces::*;
mod calls;
mod expr;
mod global_borrows;
mod graph;
mod mono;
mod stmt;
mod types_resolve;
use expr::{extract_ast_path, extract_const_vec_index, parse_bt_digits, stmt_span, unwrap_parens};
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompileKind {
    Bin,
    Lib,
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
        if out.is_empty() {
            if let Type::Enum(eid) = recv_ty {
                if let Some((geid, _)) = self.checker.types.enum_origin(eid) {
                    let owner_mod = self.checker.types.enums[eid.0].owner_mod;
                    if let Some(owner_scope) = self.all_scopes.get(owner_mod) {
                        if let Some(binding) = owner_scope.export_generic_exts.get(&(
                            ExtTargetKey::GenericEnum(GenericEnumId(geid)),
                            method.to_string(),
                        )) {
                            let geid = binding.resolve(span)?;
                            if !out.contains(&geid) {
                                out.push(geid);
                            }
                        }
                    }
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
                                span: recv_ast.span,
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
                                    span: recv_ast.span,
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
                                span: arg.span,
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
                                    span: arg.span,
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
}
