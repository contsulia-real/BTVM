//! Name resolution, composite layout & cycle check, borrow checking, full match & definite init.

use std::collections::{HashMap, HashSet};

use btvm::core::decode_balanced_int;

use crate::ast::*;
use crate::btf_lit::parse_decimal_btf;
use crate::diag::CompileError;
use crate::hir::*;
use crate::span::Span;
use crate::types::{
    EnumDef, EnumId, EnumVariantDef, FieldDef, StructDef, StructId, Type, TypeRegistry,
};

#[derive(Clone)]
struct VarEntry {
    id: VarId,
    ty: Type,
    is_var: bool,
    is_global: bool,
}

#[derive(Clone)]
struct FuncSig {
    id: FuncId,
    symbol: String,
    params: Vec<(bool, String, Type)>,
    return_type: Type,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlacePath {
    root: (VarId, bool),
    field_indices: Vec<usize>,
    place: TypedPlace,
}

fn paths_overlap(a: &PlacePath, b: &PlacePath) -> bool {
    a.root == b.root
        && a.field_indices
            .iter()
            .zip(&b.field_indices)
            .all(|(x, y)| x == y)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InitState {
    must: HashSet<VarId>,
    may: HashSet<VarId>,
}

impl InitState {
    fn new() -> Self {
        Self {
            must: HashSet::new(),
            may: HashSet::new(),
        }
    }

    fn mark_init(&mut self, id: VarId) {
        self.must.insert(id);
        self.may.insert(id);
    }

    fn intersect(&self, other: &Self) -> Self {
        Self {
            must: self.must.intersection(&other.must).copied().collect(),
            may: self.may.union(&other.may).copied().collect(),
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
    }
}

#[derive(Clone, Default)]
struct LoopFlow {
    break_inits: Vec<InitState>,
    continue_inits: Vec<InitState>,
}

struct PendingMethod<'a> {
    id: FuncId,
    sig: FuncSig,
    decl: &'a FuncDecl,
    self_ty: Type,
}

pub fn check_program(program: &Program) -> Result<TypedProgram, CompileError> {
    let mut checker = Checker {
        types: TypeRegistry::new(),
        type_names: HashMap::new(),
        globals: Vec::new(),
        global_names: HashMap::new(),
        funcs: Vec::new(),
        top_funcs: HashMap::new(),
        methods: HashMap::new(),
    };

    // Pass 0a: Register composite type names (struct & enum).
    let mut struct_decls: Vec<(StructId, &StructDecl)> = Vec::new();
    let mut enum_decls: Vec<(EnumId, &EnumDecl)> = Vec::new();

    for item in &program.items {
        match item {
            TopItem::Struct(decl) => {
                if checker.type_names.contains_key(&decl.name) || is_reserved_type_name(&decl.name)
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
                checker
                    .type_names
                    .insert(decl.name.clone(), Type::Struct(sid));
                checker.types.structs.push(StructDef {
                    id: sid,
                    name: decl.name.clone(),
                    fields: Vec::new(),
                    width_trits: 0,
                });
                struct_decls.push((sid, decl));
            }
            TopItem::Enum(decl) => {
                if checker.type_names.contains_key(&decl.name) || is_reserved_type_name(&decl.name)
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
                checker
                    .type_names
                    .insert(decl.name.clone(), Type::Enum(eid));
                let mut vdefs = Vec::with_capacity(decl.variants.len());
                let mut seen_v = HashSet::new();
                for (vidx, vdecl) in decl.variants.iter().enumerate() {
                    if !seen_v.insert(vdecl.name.as_str()) {
                        return Err(CompileError::new(
                            vdecl.span,
                            format!("duplicate variant '{}' in enum '{}'", vdecl.name, decl.name),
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
                    name: decl.name.clone(),
                    tag_ty,
                    payload_offset_trits: tag_w,
                    max_payload_width_trits: 0,
                    width_trits: tag_w,
                    variants: vdefs,
                });
                enum_decls.push((eid, decl));
            }
            TopItem::Func(_) | TopItem::Binding(_) => {}
        }
    }

    // Pass 0b: Resolve field types inside structs & enums.
    for (sid, decl) in &struct_decls {
        let mut seen_fields = HashSet::new();
        let mut fdefs = Vec::with_capacity(decl.fields.len());
        for f in &decl.fields {
            if !seen_fields.insert(f.name.as_str()) {
                return Err(CompileError::new(
                    f.span,
                    format!("duplicate field '{}' in struct '{}'", f.name, decl.name),
                ));
            }
            let fty = resolve_type(&f.ty, &checker.type_names)?;
            if fty == Type::Unit {
                return Err(CompileError::new(
                    f.span,
                    "struct fields cannot have type `unit`",
                ));
            }
            fdefs.push(FieldDef {
                name: f.name.clone(),
                ty: fty,
                is_var: f.mutability == Mutability::Var,
                offset_trits: 0,
                width_trits: 0,
            });
        }
        checker.types.structs[sid.0].fields = fdefs;
    }

    for (eid, decl) in &enum_decls {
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
                let fty = resolve_type(&f.ty, &checker.type_names)?;
                if fty == Type::Unit {
                    return Err(CompileError::new(
                        f.span,
                        "enum payload fields cannot have type `unit`",
                    ));
                }
                vfdefs.push(FieldDef {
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

    // Pass 1: Register embedded struct methods, top-level functions/extensions, and globals.
    let mut top_func_decls: Vec<(FuncId, &FuncDecl)> = Vec::new();
    let mut pending_methods: Vec<PendingMethod<'_>> = Vec::new();

    for (sid, st_decl) in &struct_decls {
        let self_ty = Type::Struct(*sid);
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
            if checker.methods.contains_key(&(self_ty, m.name.clone())) {
                return Err(CompileError::new(
                    m.span,
                    format!("duplicate method '{}' on struct '{}'", m.name, st_decl.name),
                ));
            }
            let sig = checker.register_method_sig(self_ty, &st_decl.name, m, "__m")?;
            let id = sig.id;
            checker
                .methods
                .insert((self_ty, m.name.clone()), sig.clone());
            pending_methods.push(PendingMethod {
                id,
                sig,
                decl: m,
                self_ty,
            });
        }
    }

    for item in &program.items {
        match item {
            TopItem::Struct(_) | TopItem::Enum(_) => {}
            TopItem::Func(decl) => {
                if let Some(recv_name) = &decl.receiver {
                    let recv_ty = resolve_receiver_type(recv_name, &checker.type_names, decl.span)?;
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
                                    decl.name, recv_name
                                ),
                            ));
                        }
                    }
                    if checker.methods.contains_key(&(recv_ty, decl.name.clone())) {
                        return Err(CompileError::new(
                            decl.span,
                            format!("duplicate method '{}.{}'", recv_name, decl.name),
                        ));
                    }
                    let sig = checker.register_method_sig(recv_ty, recv_name, decl, "__ext")?;
                    let id = sig.id;
                    checker
                        .methods
                        .insert((recv_ty, decl.name.clone()), sig.clone());
                    pending_methods.push(PendingMethod {
                        id,
                        sig,
                        decl,
                        self_ty: recv_ty,
                    });
                } else {
                    if decl.is_var_method {
                        return Err(CompileError::new(
                            decl.span,
                            "only struct or extension methods can be declared `var func`",
                        ));
                    }
                    if checker.type_names.contains_key(&decl.name)
                        || checker.top_funcs.contains_key(&decl.name)
                        || checker.global_names.contains_key(&decl.name)
                    {
                        return Err(CompileError::new(
                            decl.span,
                            format!("duplicate top-level symbol '{}'", decl.name),
                        ));
                    }
                    let mut params = Vec::with_capacity(decl.params.len());
                    for p in &decl.params {
                        let ty = resolve_type(&p.ty, &checker.type_names)?;
                        params.push((p.is_var, p.name.clone(), ty));
                    }
                    let ret_ty = resolve_type(&decl.return_type, &checker.type_names)?;
                    let id = FuncId(checker.funcs.len());
                    let sig = FuncSig {
                        id,
                        symbol: decl.name.clone(),
                        params,
                        return_type: ret_ty,
                    };
                    checker.funcs.push(None);
                    checker.top_funcs.insert(decl.name.clone(), sig);
                    top_func_decls.push((id, decl));
                }
            }
            TopItem::Binding(bind) => {
                if checker.type_names.contains_key(&bind.name)
                    || checker.top_funcs.contains_key(&bind.name)
                    || checker.global_names.contains_key(&bind.name)
                {
                    return Err(CompileError::new(
                        bind.span,
                        format!("duplicate top-level symbol '{}'", bind.name),
                    ));
                }
                let ty = match &bind.ty {
                    Some(tr) => resolve_type(tr, &checker.type_names)?,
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
                let init_expr = bind.init.as_ref().ok_or_else(|| {
                    CompileError::new(bind.span, "global variables must be initialized")
                })?;
                let typed_init = checker.check_global_init(init_expr, ty)?;
                let id = VarId(checker.globals.len());
                checker.global_names.insert(
                    bind.name.clone(),
                    VarEntry {
                        id,
                        ty,
                        is_var: bind.mutability == Mutability::Var,
                        is_global: true,
                    },
                );
                checker.globals.push(TypedGlobal {
                    id,
                    name: bind.name.clone(),
                    ty,
                    is_var: bind.mutability == Mutability::Var,
                    init: Some(typed_init),
                    span: bind.span,
                });
            }
        }
    }

    // Verify `main` entrypoint: P3-A2 requires `func main() -> i27`.
    let main_sig = checker.top_funcs.get("main").cloned().ok_or_else(|| {
        CompileError::new(Span::default(), "missing entrypoint `func main() -> i27`")
    })?;
    if !main_sig.params.is_empty() || main_sig.return_type != Type::I27 {
        return Err(CompileError::new(
            Span::default(),
            "entrypoint must have signature `func main() -> i27`",
        ));
    }

    // Pass 2: Check all functions and methods.
    for (id, decl) in top_func_decls {
        let sig = checker.top_funcs[&decl.name].clone();
        checker.check_func_body(id, &sig, decl, &[], None)?;
    }
    for pm in pending_methods {
        checker.check_func_body(pm.id, &pm.sig, pm.decl, &[], Some(pm.self_ty))?;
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

fn is_reserved_type_name(name: &str) -> bool {
    Type::from_name(name).is_some()
        || matches!(name, "_" | "vec" | "list" | "string" | "ptr" | "self")
}

fn resolve_receiver_type(
    name: &str,
    type_names: &HashMap<String, Type>,
    span: Span,
) -> Result<Type, CompileError> {
    if let Some(t) = Type::from_name(name) {
        return Ok(t);
    }
    if let Some(&t) = type_names.get(name) {
        return Ok(t);
    }
    Err(CompileError::new(
        span,
        format!("unknown receiver type '{name}'"),
    ))
}

fn resolve_type(tr: &TypeRef, type_names: &HashMap<String, Type>) -> Result<Type, CompileError> {
    if !tr.generics.is_empty() || tr.nullable {
        return Err(CompileError::new(
            tr.span,
            "generic and nullable types are deferred to P3-A3/A4/B",
        ));
    }
    if let Some(t) = Type::from_name(&tr.name) {
        return Ok(t);
    }
    if let Some(&t) = type_names.get(&tr.name) {
        return Ok(t);
    }
    Err(CompileError::new(
        tr.span,
        format!("unknown type '{}'", tr.name),
    ))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum VisitState {
    Visiting,
    Done,
}

fn compute_composite_layouts(
    types: &mut TypeRegistry,
    struct_decls: &[(StructId, &StructDecl)],
    enum_decls: &[(EnumId, &EnumDecl)],
) -> Result<(), CompileError> {
    let mut state: HashMap<(bool, usize), VisitState> = HashMap::new();

    fn visit(
        key: (bool, usize), // (is_enum, idx)
        span: Span,
        types: &mut TypeRegistry,
        struct_decls: &[(StructId, &StructDecl)],
        enum_decls: &[(EnumId, &EnumDecl)],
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
                let fspan = struct_decls[sid].1.fields[fidx].span;
                let fw = match fty {
                    Type::Struct(cs) => {
                        visit((false, cs.0), fspan, types, struct_decls, enum_decls, state)?
                    }
                    Type::Enum(ce) => {
                        visit((true, ce.0), fspan, types, struct_decls, enum_decls, state)?
                    }
                    scalar => scalar.width_trits(),
                };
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
                    let fspan = enum_decls[eid].1.variants[vidx].fields[fidx].span;
                    let fw = match fty {
                        Type::Struct(cs) => {
                            visit((false, cs.0), fspan, types, struct_decls, enum_decls, state)?
                        }
                        Type::Enum(ce) => {
                            visit((true, ce.0), fspan, types, struct_decls, enum_decls, state)?
                        }
                        scalar => scalar.width_trits(),
                    };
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
            let total = payload_base + max_payload;
            types.enums[eid].max_payload_width_trits = max_payload;
            types.enums[eid].width_trits = total;
            state.insert(key, VisitState::Done);
            Ok(total)
        }
    }

    for (sid, decl) in struct_decls {
        visit(
            (false, sid.0),
            decl.span,
            types,
            struct_decls,
            enum_decls,
            &mut state,
        )?;
    }
    for (eid, decl) in enum_decls {
        visit(
            (true, eid.0),
            decl.span,
            types,
            struct_decls,
            enum_decls,
            &mut state,
        )?;
    }
    Ok(())
}

struct Checker {
    types: TypeRegistry,
    type_names: HashMap<String, Type>,
    globals: Vec<TypedGlobal>,
    global_names: HashMap<String, VarEntry>,
    funcs: Vec<Option<TypedFunc>>,
    top_funcs: HashMap<String, FuncSig>,
    methods: HashMap<(Type, String), FuncSig>,
}

impl Checker {
    fn register_method_sig(
        &mut self,
        recv_ty: Type,
        recv_name: &str,
        decl: &FuncDecl,
        prefix: &str,
    ) -> Result<FuncSig, CompileError> {
        let mut params = Vec::with_capacity(decl.params.len() + 1);
        params.push((decl.is_var_method, "self".to_string(), recv_ty));
        for p in &decl.params {
            if p.name == "self" {
                return Err(CompileError::new(
                    p.span,
                    "method parameter cannot be named 'self'",
                ));
            }
            let ty = resolve_type(&p.ty, &self.type_names)?;
            params.push((p.is_var, p.name.clone(), ty));
        }
        let ret_ty = resolve_type(&decl.return_type, &self.type_names)?;
        let id = FuncId(self.funcs.len());
        let symbol = format!("{prefix}_{recv_name}__{}__{}", decl.name, id.0);
        let sig = FuncSig {
            id,
            symbol,
            params,
            return_type: ret_ty,
        };
        self.funcs.push(None);
        Ok(sig)
    }

    fn check_global_init(&self, expr: &Expr, target: Type) -> Result<TypedExpr, CompileError> {
        let mut funcs_scratch = Vec::new();
        let mut fn_ctx = FnChecker {
            types: &self.types,
            type_names: &self.type_names,
            globals: &self.global_names,
            all_funcs: &mut funcs_scratch,
            top_funcs: &self.top_funcs,
            methods: &self.methods,
            local_scopes: vec![HashMap::new()],
            func_scopes: vec![HashMap::new()],
            locals: Vec::new(),
            init: InitState::new(),
            return_type: Type::Unit,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: true,
            self_var: None,
            symbol_prefix: "__global",
        };
        let checked = fn_ctx.check_expr(expr, Some(target))?;
        debug_assert!(fn_ctx.locals.is_empty());
        fn_ctx.coerce_to(checked, target, expr.span)
    }

    fn check_func_body(
        &mut self,
        id: FuncId,
        sig: &FuncSig,
        decl: &FuncDecl,
        outer_funcs: &[HashMap<String, FuncSig>],
        self_ty: Option<Type>,
    ) -> Result<(), CompileError> {
        let mut func_scopes = outer_funcs.to_vec();
        func_scopes.push(HashMap::new());
        let mut fn_ctx = FnChecker {
            types: &self.types,
            type_names: &self.type_names,
            globals: &self.global_names,
            all_funcs: &mut self.funcs,
            top_funcs: &self.top_funcs,
            methods: &self.methods,
            local_scopes: vec![HashMap::new()],
            func_scopes,
            locals: Vec::new(),
            init: InitState::new(),
            return_type: sig.return_type,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: false,
            self_var: None,
            symbol_prefix: &sig.symbol,
        };

        let mut param_ids = Vec::with_capacity(sig.params.len());
        for (idx, (p_is_var, pname, pty)) in sig.params.iter().enumerate() {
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
            fn_ctx.locals.push(TypedVar {
                id: pid,
                name: pname.clone(),
                ty: *pty,
                is_var: *p_is_var,
                is_param: true,
            });
            fn_ctx.local_scopes[0].insert(
                pname.clone(),
                VarEntry {
                    id: pid,
                    ty: *pty,
                    is_var: *p_is_var,
                    is_global: false,
                },
            );
            fn_ctx.init.mark_init(pid);
            param_ids.push(pid);
            if idx == 0 && self_ty.is_some() {
                fn_ctx.self_var = Some((pid, *pty, *p_is_var));
            }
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
    types: &'a TypeRegistry,
    type_names: &'a HashMap<String, Type>,
    globals: &'a HashMap<String, VarEntry>,
    all_funcs: &'a mut Vec<Option<TypedFunc>>,
    top_funcs: &'a HashMap<String, FuncSig>,
    methods: &'a HashMap<(Type, String), FuncSig>,
    local_scopes: Vec<HashMap<String, VarEntry>>,
    func_scopes: Vec<HashMap<String, FuncSig>>,
    locals: Vec<TypedVar>,
    init: InitState,
    return_type: Type,
    loop_stack: Vec<LoopFlow>,
    reachable: bool,
    in_global_init: bool,
    self_var: Option<(VarId, Type, bool)>,
    symbol_prefix: &'a str,
}

impl<'a> FnChecker<'a> {
    fn lookup_var(&self, name: &str) -> Option<&VarEntry> {
        for scope in self.local_scopes.iter().rev() {
            if let Some(entry) = scope.get(name) {
                return Some(entry);
            }
        }
        self.globals.get(name)
    }

    fn lookup_local_only(&self, name: &str) -> Option<&VarEntry> {
        for scope in self.local_scopes.iter().rev() {
            if let Some(entry) = scope.get(name) {
                return Some(entry);
            }
        }
        None
    }

    fn lookup_self_field(&self, name: &str) -> Option<(VarId, usize, &FieldDef, bool)> {
        let (sid_var, ty, self_is_var) = self.self_var?;
        let Type::Struct(sid) = ty else {
            return None;
        };
        self.types.structs[sid.0]
            .fields
            .iter()
            .enumerate()
            .find(|(_, f)| f.name == name)
            .map(|(idx, f)| (sid_var, idx, f, self_is_var))
    }

    fn lookup_func(&self, name: &str) -> Option<FuncSig> {
        for scope in self.func_scopes.iter().rev() {
            if let Some(sig) = scope.get(name) {
                return Some(sig.clone());
            }
        }
        self.top_funcs.get(name).cloned()
    }

    fn has_value(&self, name: &str) -> bool {
        self.lookup_local_only(name).is_some()
            || self.lookup_self_field(name).is_some()
            || self.globals.contains_key(name)
            || self.lookup_func(name).is_some()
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
        let mut stmts = Vec::new();

        for stmt in &block.stmts {
            if let Stmt::LocalFunc(decl) = stmt {
                if self.in_global_init {
                    return Err(CompileError::new(
                        decl.span,
                        "local functions are not allowed in global initializers",
                    ));
                }
                if decl.receiver.is_some() || decl.is_var_method {
                    return Err(CompileError::new(
                        decl.span,
                        "local functions cannot have receivers or `var func` modifier",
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
                    params.push((
                        p.is_var,
                        p.name.clone(),
                        resolve_type(&p.ty, self.type_names)?,
                    ));
                }
                let ret_ty = resolve_type(&decl.return_type, self.type_names)?;
                let fid = FuncId(self.all_funcs.len());
                self.all_funcs.push(None);
                let symbol = format!("{}__{}__{}", self.symbol_prefix, decl.name, fid.0);
                let sig = FuncSig {
                    id: fid,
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
                    type_names: self.type_names,
                    globals: self.globals,
                    all_funcs: self.all_funcs,
                    top_funcs: self.top_funcs,
                    methods: self.methods,
                    local_scopes: vec![HashMap::new()],
                    func_scopes: self.func_scopes.clone(),
                    locals: Vec::new(),
                    init: InitState::new(),
                    return_type: sig.return_type,
                    loop_stack: Vec::new(),
                    reachable: true,
                    in_global_init: false,
                    self_var: None,
                    symbol_prefix: &sig.symbol.clone(),
                };
                let mut param_ids = Vec::new();
                for (p_is_var, pname, pty) in &sig.params {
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
                    nested.locals.push(TypedVar {
                        id: pid,
                        name: pname.clone(),
                        ty: *pty,
                        is_var: *p_is_var,
                        is_param: true,
                    });
                    nested.local_scopes[0].insert(
                        pname.clone(),
                        VarEntry {
                            id: pid,
                            ty: *pty,
                            is_var: *p_is_var,
                            is_global: false,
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
            let checked = self.check_stmt(stmt)?;
            stmts.extend(checked);
        }

        self.func_scopes.pop();
        self.local_scopes.pop();
        Ok(TypedBlock { stmts })
    }

    fn resolve_assign_place(
        &self,
        target: &AssignTarget,
    ) -> Result<(PlacePath, bool), CompileError> {
        let mut field_indices = Vec::new();
        let (
            root_id,
            root_is_global,
            root_is_var,
            mut cur_ty,
            mut offset_trits,
            mut all_fields_var,
        ) = if let Some(entry) = self.lookup_local_only(&target.base) {
            (entry.id, false, entry.is_var, entry.ty, 0u32, true)
        } else if let Some((self_id, fidx, fdef, self_is_var)) =
            self.lookup_self_field(&target.base)
        {
            field_indices.push(fidx);
            (
                self_id,
                false,
                self_is_var,
                fdef.ty,
                fdef.offset_trits,
                fdef.is_var,
            )
        } else if let Some(entry) = self.globals.get(&target.base) {
            (entry.id, true, entry.is_var, entry.ty, 0u32, true)
        } else {
            return Err(CompileError::new(
                target.span,
                format!("unknown variable '{}'", target.base),
            ));
        };

        for fname in &target.fields {
            let Type::Struct(sid) = cur_ty else {
                return Err(CompileError::new(
                    target.span,
                    format!(
                        "cannot access field '{fname}' on non-struct type `{}`",
                        self.types.type_name(cur_ty)
                    ),
                ));
            };
            let Some((fidx, fdef)) = self.types.structs[sid.0]
                .fields
                .iter()
                .enumerate()
                .find(|(_, f)| &f.name == fname)
            else {
                return Err(CompileError::new(
                    target.span,
                    format!(
                        "struct `{}` has no field '{fname}'",
                        self.types.structs[sid.0].name
                    ),
                ));
            };
            field_indices.push(fidx);
            offset_trits += fdef.offset_trits;
            cur_ty = fdef.ty;
            all_fields_var &= fdef.is_var;
        }

        Ok((
            PlacePath {
                root: (root_id, root_is_global),
                field_indices,
                place: TypedPlace {
                    root: root_id,
                    is_global: root_is_global,
                    offset_trits,
                    ty: cur_ty,
                },
            },
            root_is_var && all_fields_var,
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
            Stmt::Binding(bind) => {
                if self.name_in_current_scope(&bind.name) {
                    return Err(CompileError::new(
                        bind.span,
                        format!("duplicate declaration '{}'", bind.name),
                    ));
                }
                let explicit_ty = match &bind.ty {
                    Some(tr) => Some(resolve_type(tr, self.type_names)?),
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
                        let e = self.check_expr(init, Some(t))?;
                        let coerced = self.coerce_to(e, t, init.span)?;
                        let id = self.alloc_local(bind, t);
                        if self.reachable {
                            self.init.mark_init(id);
                        }
                        out.push(TypedStmt::Assign {
                            target: TypedPlace {
                                root: id,
                                is_global: false,
                                offset_trits: 0,
                                ty: t,
                            },
                            value: coerced,
                        });
                    }
                    (None, Some(init)) => {
                        let e = self.check_expr(init, None)?;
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
                                root: id,
                                is_global: false,
                                offset_trits: 0,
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
                let (path, is_fully_var) = self.resolve_assign_place(target)?;
                let has_field_proj = !path.field_indices.is_empty();
                let place = path.place;

                if *op == AssignOp::Assign {
                    if has_field_proj {
                        if !place.is_global && !self.init.must.contains(&place.root) {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "variable '{}' may be uninitialized before field write",
                                    target.base
                                ),
                            ));
                        }
                        if !is_fully_var {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "cannot mutate immutable `val` binding or field in '{}'",
                                    target.base
                                ),
                            ));
                        }
                        let e = self.check_expr(value, Some(place.ty))?;
                        let coerced = self.coerce_to(e, place.ty, *span)?;
                        Ok(vec![TypedStmt::Assign {
                            target: place,
                            value: coerced,
                        }])
                    } else {
                        if !is_fully_var && (place.is_global || self.init.may.contains(&place.root))
                        {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "cannot reassign immutable `val` variable '{}'",
                                    target.base
                                ),
                            ));
                        }
                        let e = self.check_expr(value, Some(place.ty))?;
                        let coerced = self.coerce_to(e, place.ty, *span)?;
                        if self.reachable {
                            if !is_fully_var && self.init.may.contains(&place.root) {
                                return Err(CompileError::new(
                                    *span,
                                    format!(
                                        "cannot reassign immutable `val` variable '{}'",
                                        target.base
                                    ),
                                ));
                            }
                            self.init.mark_init(place.root);
                        }
                        Ok(vec![TypedStmt::Assign {
                            target: place,
                            value: coerced,
                        }])
                    }
                } else {
                    if !is_fully_var {
                        return Err(CompileError::new(
                            *span,
                            format!("cannot compound-assign immutable `val` '{}'", target.base),
                        ));
                    }
                    if !place.is_global && !self.init.must.contains(&place.root) {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "variable '{}' may be uninitialized before read",
                                target.base
                            ),
                        ));
                    }
                    let bin_op = match op {
                        AssignOp::AddAssign => BinaryOp::Add,
                        AssignOp::SubAssign => BinaryOp::Sub,
                        AssignOp::MulAssign => BinaryOp::Mul,
                        AssignOp::DivAssign => BinaryOp::Div,
                        AssignOp::ModAssign => BinaryOp::Mod,
                        AssignOp::Assign => unreachable!(),
                    };
                    if !place.ty.is_numeric() || (bin_op == BinaryOp::Mod && place.ty.is_float()) {
                        return Err(CompileError::new(
                            *span,
                            format!(
                                "invalid compound assignment on type '{}'",
                                self.types.type_name(place.ty)
                            ),
                        ));
                    }
                    let rhs = self.check_expr(value, Some(place.ty))?;
                    let rhs_coerced = self.coerce_to(rhs, place.ty, *span)?;
                    let base_ty = if place.is_global {
                        self.globals[&target.base].ty
                    } else {
                        self.locals[place.root.0].ty
                    };
                    let lhs_expr = if place.offset_trits == 0 && base_ty == place.ty {
                        TypedExpr {
                            kind: TypedExprKind::Var {
                                id: place.root,
                                is_global: place.is_global,
                            },
                            ty: place.ty,
                            span: *span,
                        }
                    } else {
                        TypedExpr {
                            kind: TypedExprKind::FieldAccess {
                                base: Box::new(TypedExpr {
                                    kind: TypedExprKind::Var {
                                        id: place.root,
                                        is_global: place.is_global,
                                    },
                                    ty: base_ty,
                                    span: *span,
                                }),
                                offset_trits: place.offset_trits,
                            },
                            ty: place.ty,
                            span: *span,
                        }
                    };
                    let combined = TypedExpr {
                        kind: TypedExprKind::Binary {
                            op: bin_op,
                            lhs: Box::new(lhs_expr),
                            rhs: Box::new(rhs_coerced),
                        },
                        ty: place.ty,
                        span: *span,
                    };
                    Ok(vec![TypedStmt::Assign {
                        target: place,
                        value: combined,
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
                            Some(TypedBlock { stmts: es }),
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
                        let checked = self.check_expr(e, Some(ty))?;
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
                let (scrutinee, arms, _) = self.check_match(m, false)?;
                Ok(vec![TypedStmt::Match { scrutinee, arms }])
            }
            Stmt::Expr { expr, .. } => {
                let e = self.check_expr(expr, None)?;
                Ok(vec![TypedStmt::Expr(e)])
            }
        }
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
        });
        self.local_scopes.last_mut().unwrap().insert(
            bind.name.clone(),
            VarEntry {
                id,
                ty,
                is_var,
                is_global: false,
            },
        );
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
        });
        self.local_scopes.last_mut().unwrap().insert(
            name.to_string(),
            VarEntry {
                id,
                ty,
                is_var: false,
                is_global: false,
            },
        );
        self.init.mark_init(id);
        Ok(id)
    }

    fn check_match(
        &mut self,
        m: &MatchNode,
        as_expr: bool,
    ) -> Result<(TypedExpr, Vec<TypedMatchArm>, Option<Type>), CompileError> {
        let scr = self.check_expr(&m.scrutinee, None)?;
        if scr.ty == Type::Unit {
            return Err(CompileError::new(
                m.scrutinee.span,
                "cannot `match` on `unit` expression",
            ));
        }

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

            let pat_res: Result<TypedPattern, CompileError> = (|| match &arm.pattern {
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
                    if let Some(sig) = self.lookup_func(name) {
                        if self.in_global_init {
                            return Err(CompileError::new(
                                *span,
                                "predicate match patterns are not allowed in global initializers",
                            ));
                        }
                        if sig.params.len() != 1
                            || sig.params[0].0
                            || sig.return_type != Type::Bool
                            || !scr.ty.can_implicit_widen(sig.params[0].2)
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
                    if let Some(entry) = self.lookup_var(name).cloned() {
                        if entry.is_var {
                            return Err(CompileError::new(
                                *span,
                                format!(
                                    "match pattern variable '{name}' must be an immutable `val`"
                                ),
                            ));
                        }
                        if !entry.is_global && !self.init.must.contains(&entry.id) {
                            return Err(CompileError::new(
                                *span,
                                format!("constant '{name}' may be uninitialized in match pattern"),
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
                Pattern::EnumVariant {
                    enum_name,
                    variant,
                    bindings,
                    span,
                } => {
                    let Some(&Type::Enum(eid)) = self.type_names.get(enum_name) else {
                        return Err(CompileError::new(
                            *span,
                            format!("unknown enum '{enum_name}' in match pattern"),
                        ));
                    };
                    if Type::Enum(eid) != scr.ty {
                        return Err(CompileError::new(
                                *span,
                                format!(
                                    "enum pattern `{enum_name}.{variant}` does not match scrutinee type `{}`",
                                    self.types.type_name(scr.ty)
                                ),
                            ));
                    }
                    let Some((vidx, vdef)) = self.types.enums[eid.0]
                        .variants
                        .iter()
                        .enumerate()
                        .find(|(_, v)| &v.name == variant)
                    else {
                        return Err(CompileError::new(
                            *span,
                            format!("enum '{enum_name}' has no variant '{variant}'"),
                        ));
                    };
                    if seen_variants[vidx] {
                        return Err(CompileError::new(
                            *span,
                            format!("duplicate match arm for '{enum_name}.{variant}'"),
                        ));
                    }
                    seen_variants[vidx] = true;
                    if bindings.len() != vdef.fields.len() {
                        return Err(CompileError::new(
                                *span,
                                format!(
                                    "variant '{enum_name}.{variant}' expects {} pattern bindings, found {}",
                                    vdef.fields.len(),
                                    bindings.len()
                                ),
                            ));
                    }
                    let mut typed_bindings = Vec::with_capacity(bindings.len());
                    for (b, fdef) in bindings.iter().zip(&vdef.fields) {
                        match b {
                            PatternBinding::Wildcard(_) => {}
                            PatternBinding::Ident(bname, bspan) => {
                                if self.in_global_init {
                                    return Err(CompileError::new(
                                        *bspan,
                                        "enum pattern bindings are not allowed in global initializers",
                                    ));
                                }
                                let bid = self.alloc_pattern_binding(bname, fdef.ty, *bspan)?;
                                typed_bindings.push((fdef.offset_trits, bid, fdef.ty));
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
                        self.check_expr(e, result_ty).map(|checked| {
                            (TypedBlock { stmts: Vec::new() }, Some(checked), e.span)
                        })
                    } else {
                        self.check_expr(e, None).map(|checked| {
                            (
                                TypedBlock {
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
                        self.check_value_block(b).map(|(tb, val)| {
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
                    Some(prev) => prev.unify_branch(checked.ty).ok_or_else(|| {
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
        Ok((scr, typed_arms, result_ty))
    }

    fn is_untyped_literal(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::IntLit(_) | ExprKind::FloatLit(_) => true,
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

    fn extract_lvalue_path_for_call(
        &self,
        expr: &Expr,
        require_mutable: bool,
    ) -> Result<Option<(PlacePath, TypedExpr)>, CompileError> {
        // Walk Ident(.field)* chain.
        let mut fields: Vec<&str> = Vec::new();
        let mut cur = expr;
        loop {
            match &cur.kind {
                ExprKind::Ident(base) => {
                    fields.reverse();
                    let target = AssignTarget {
                        base: base.clone(),
                        fields: fields.into_iter().map(str::to_string).collect(),
                        span: expr.span,
                    };
                    let Ok((path, is_fully_var)) = self.resolve_assign_place(&target) else {
                        if require_mutable {
                            return Err(CompileError::new(
                                expr.span,
                                "`var` argument must be a mutable initialized variable or `var` field",
                            ));
                        }
                        return Ok(None);
                    };
                    if !path.place.is_global && !self.init.must.contains(&path.place.root) {
                        if require_mutable {
                            return Err(CompileError::new(
                                expr.span,
                                format!("variable '{}' used before definite initialization", base),
                            ));
                        }
                        return Ok(None);
                    }
                    if require_mutable && !is_fully_var {
                        return Err(CompileError::new(
                            expr.span,
                            "cannot pass immutable `val` variable or field to `var` parameter",
                        ));
                    }
                    let base_ty = if path.place.is_global {
                        self.globals[base].ty
                    } else {
                        self.locals[path.place.root.0].ty
                    };
                    let root_expr = TypedExpr {
                        kind: TypedExprKind::Var {
                            id: path.place.root,
                            is_global: path.place.is_global,
                        },
                        ty: base_ty,
                        span: expr.span,
                    };
                    let typed = if path.place.offset_trits == 0 && base_ty == path.place.ty {
                        root_expr
                    } else {
                        TypedExpr {
                            kind: TypedExprKind::FieldAccess {
                                base: Box::new(root_expr),
                                offset_trits: path.place.offset_trits,
                            },
                            ty: path.place.ty,
                            span: expr.span,
                        }
                    };
                    return Ok(Some((path, typed)));
                }
                ExprKind::MemberAccess { target, member } => {
                    fields.push(member);
                    cur = target;
                }
                _ => {
                    if require_mutable {
                        return Err(CompileError::new(
                            expr.span,
                            "`var` argument must be an addressable mutable variable or field",
                        ));
                    }
                    return Ok(None);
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

        for (idx, (arg, (is_var_param, _, pty))) in arg_exprs.iter().zip(&sig.params).enumerate() {
            if *is_var_param {
                let Some((path, typed)) = self.extract_lvalue_path_for_call(arg, true)? else {
                    unreachable!("require_mutable returns Err on None");
                };
                if path.place.ty != *pty {
                    return Err(CompileError::new(
                        arg.span,
                        format!(
                            "`var` parameter prohibits implicit widening: expected `{}`, found `{}`",
                            self.types.type_name(*pty),
                            self.types.type_name(path.place.ty)
                        ),
                    ));
                }
                arg_paths.push((idx, true, *pty, path));
                typed_args.push(typed);
            } else {
                if let Some((path, _)) = self.extract_lvalue_path_for_call(arg, false)? {
                    arg_paths.push((idx, false, *pty, path));
                }
                let checked = if idx == 0 {
                    if let Some(pf) = pre_first.take() {
                        pf
                    } else {
                        self.check_expr(arg, Some(*pty))?
                    }
                } else {
                    self.check_expr(arg, Some(*pty))?
                };
                typed_args.push(self.coerce_to(checked, *pty, arg.span)?);
            }
        }

        // Enforce §5.2 exclusive mutable borrow invariant within this call.
        for a in 0..arg_paths.len() {
            for b in (a + 1)..arg_paths.len() {
                let (_, a_var, _, ref a_path) = arg_paths[a];
                let (_, b_var, _, ref b_path) = arg_paths[b];
                if (a_var || b_var) && paths_overlap(a_path, b_path) {
                    return Err(CompileError::new(
                        span,
                        "cannot pass overlapping mutable `var` borrows to the same call",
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
        let l = self.coerce_to(lt, common, lhs.span)?;
        let r = self.coerce_to(rt, common, rhs.span)?;
        Ok(TypedExpr {
            kind: TypedExprKind::Cmp3 {
                lhs: Box::new(l),
                rhs: Box::new(r),
            },
            ty: Type::Trit,
            span,
        })
    }

    fn check_method_call(
        &mut self,
        recv_expr: &Expr,
        method: &str,
        explicit_args: &[Expr],
        span: Span,
        is_infix: bool,
    ) -> Result<TypedExpr, CompileError> {
        let recv_typed = self.check_expr(recv_expr, None)?;
        if method == "cmp"
            && recv_typed.ty.is_int()
            && explicit_args.len() == 1
            && !self
                .methods
                .contains_key(&(recv_typed.ty, "cmp".to_string()))
        {
            return self.check_cmp3(recv_expr, &explicit_args[0], span);
        }
        let sig = self
            .methods
            .get(&(recv_typed.ty, method.to_string()))
            .cloned()
            .ok_or_else(|| {
                CompileError::new(
                    span,
                    format!(
                        "type `{}` has no method '{method}'",
                        self.types.type_name(recv_typed.ty)
                    ),
                )
            })?;
        if is_infix && sig.params.len() != 2 {
            return Err(CompileError::new(
                span,
                format!(
                    "infix method '{method}' must accept exactly 1 explicit argument (found {})",
                    sig.params.len().saturating_sub(1)
                ),
            ));
        }
        let pre_recv = if sig.params[0].0 {
            None
        } else {
            Some(recv_typed)
        };
        let mut all_args = Vec::with_capacity(1 + explicit_args.len());
        all_args.push(recv_expr);
        for a in explicit_args {
            all_args.push(a);
        }
        self.check_call_with_args(&sig, method, &all_args, pre_recv, span)
    }

    fn check_expr(&mut self, expr: &Expr, hint: Option<Type>) -> Result<TypedExpr, CompileError> {
        match &expr.kind {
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
            ExprKind::Ident(name) => {
                if let Some(entry) = self.lookup_local_only(name).cloned() {
                    if !self.init.must.contains(&entry.id) {
                        return Err(CompileError::new(
                            expr.span,
                            format!("variable '{name}' used before definite initialization"),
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
                if let Some((self_id, _, fdef, _)) = self.lookup_self_field(name) {
                    let self_ty = self.self_var.unwrap().1;
                    return Ok(TypedExpr {
                        kind: TypedExprKind::FieldAccess {
                            base: Box::new(TypedExpr {
                                kind: TypedExprKind::Var {
                                    id: self_id,
                                    is_global: false,
                                },
                                ty: self_ty,
                                span: expr.span,
                            }),
                            offset_trits: fdef.offset_trits,
                        },
                        ty: fdef.ty,
                        span: expr.span,
                    });
                }
                let entry = self.globals.get(name).cloned().ok_or_else(|| {
                    CompileError::new(expr.span, format!("unknown identifier '{name}'"))
                })?;
                Ok(TypedExpr {
                    kind: TypedExprKind::Var {
                        id: entry.id,
                        is_global: true,
                    },
                    ty: entry.ty,
                    span: expr.span,
                })
            }
            ExprKind::StructLit { type_name, fields } => {
                let Some(&Type::Struct(sid)) = self.type_names.get(type_name) else {
                    return Err(CompileError::new(
                        expr.span,
                        format!("unknown struct type '{type_name}'"),
                    ));
                };
                let sdef = &self.types.structs[sid.0];
                let mut provided = HashMap::with_capacity(fields.len());
                let mut typed_fields = Vec::with_capacity(fields.len());
                for (fname, fexpr, fspan) in fields {
                    if provided.contains_key(fname.as_str()) {
                        return Err(CompileError::new(
                            *fspan,
                            format!("duplicate field '{fname}' in '{type_name}' literal"),
                        ));
                    }
                    let Some(fdef) = sdef.fields.iter().find(|f| &f.name == fname) else {
                        return Err(CompileError::new(
                            *fspan,
                            format!("struct '{type_name}' has no field '{fname}'"),
                        ));
                    };
                    let checked = self.check_expr(fexpr, Some(fdef.ty))?;
                    let coerced = self.coerce_to(checked, fdef.ty, fexpr.span)?;
                    provided.insert(fname.as_str(), fdef.offset_trits);
                    typed_fields.push((fdef.offset_trits, coerced));
                }
                for fdef in &sdef.fields {
                    if !provided.contains_key(fdef.name.as_str()) {
                        return Err(CompileError::new(
                            expr.span,
                            format!("missing field '{}' in '{type_name}' literal", fdef.name),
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
                if let ExprKind::Ident(ename) = &target.kind {
                    if !self.has_value(ename) {
                        if let Some(&Type::Enum(eid)) = self.type_names.get(ename) {
                            let edef = &self.types.enums[eid.0];
                            let Some((vidx, vdef)) = edef
                                .variants
                                .iter()
                                .enumerate()
                                .find(|(_, v)| &v.name == member)
                            else {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!("enum '{ename}' has no variant '{member}'"),
                                ));
                            };
                            if !vdef.fields.is_empty() {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!(
                                        "variant '{ename}.{member}' requires {} argument(s)",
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
                    }
                }
                let base = self.check_expr(target, None)?;
                let Type::Struct(sid) = base.ty else {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "cannot access field '{member}' on non-struct type `{}`",
                            self.types.type_name(base.ty)
                        ),
                    ));
                };
                let Some(fdef) = self.types.structs[sid.0]
                    .fields
                    .iter()
                    .find(|f| &f.name == member)
                else {
                    return Err(CompileError::new(
                        expr.span,
                        format!(
                            "struct `{}` has no field '{member}'",
                            self.types.structs[sid.0].name
                        ),
                    ));
                };
                Ok(TypedExpr {
                    kind: TypedExprKind::FieldAccess {
                        offset_trits: fdef.offset_trits,
                        base: Box::new(base),
                    },
                    ty: fdef.ty,
                    span: expr.span,
                })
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
                if let ExprKind::Ident(ename) = &target.kind {
                    if !self.has_value(ename) {
                        if let Some(&Type::Enum(eid)) = self.type_names.get(ename) {
                            let edef = &self.types.enums[eid.0];
                            let Some((vidx, vdef)) = edef
                                .variants
                                .iter()
                                .enumerate()
                                .find(|(_, v)| &v.name == member)
                            else {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!("enum '{ename}' has no variant '{member}'"),
                                ));
                            };
                            if args.len() != vdef.fields.len() {
                                return Err(CompileError::new(
                                    expr.span,
                                    format!(
                                        "variant '{ename}.{member}' expects {} argument(s), found {}",
                                        vdef.fields.len(),
                                        args.len()
                                    ),
                                ));
                            }
                            let mut typed_args = Vec::with_capacity(args.len());
                            for (a, fdef) in args.iter().zip(&vdef.fields) {
                                let checked = self.check_expr(a, Some(fdef.ty))?;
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
            ExprKind::Unary { op, expr: inner } => {
                let inner_typed = self.check_expr(inner, hint)?;
                match op {
                    UnaryOp::Neg => {
                        if !inner_typed.ty.is_numeric() {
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
                        if inner_typed.ty != Type::Trit {
                            return Err(CompileError::new(
                                expr.span,
                                format!(
                                    "`~` requires `trit`, found `{}`",
                                    self.types.type_name(inner_typed.ty)
                                ),
                            ));
                        }
                        Ok(TypedExpr {
                            kind: TypedExprKind::Unary {
                                op: UnaryOp::NotTrit,
                                expr: Box::new(inner_typed),
                            },
                            ty: Type::Trit,
                            span: expr.span,
                        })
                    }
                }
            }
            ExprKind::Binary { op, lhs, rhs } => self.check_binary(*op, lhs, rhs, expr.span),
            ExprKind::Cast {
                kind,
                expr: inner,
                target,
            } => {
                let tgt = resolve_type(target, self.type_names)?;
                let inner_typed = self.check_expr(inner, None)?;
                let from_ty = inner_typed.ty;
                match kind {
                    CastKind::As => {
                        if from_ty == Type::Bool && tgt == Type::Trit {
                            return Err(CompileError::new(
                                expr.span,
                                "`bool as trit` is forbidden; use `b to trit`",
                            ));
                        }
                        if !from_ty.can_implicit_widen(tgt) {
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
                        "indirect function values are not supported in P3-A2",
                    ));
                };
                self.check_call(name, args, expr.span)
            }
            ExprKind::PrefixCall { callee, arg } => {
                self.check_call(callee, std::slice::from_ref(arg.as_ref()), expr.span)
            }
            ExprKind::Index { .. } | ExprKind::StringLit(_) | ExprKind::NullLit => {
                Err(CompileError::new(
                    expr.span,
                    "strings, pointers, and indexing are deferred to P3-A3/A4",
                ))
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
                            self.types.type_name(c.ty)
                        ),
                    ));
                }
                let after_cond_init = self.init.clone();
                let after_cond_reach = self.reachable;
                let (mut tb, then_val) = self.check_value_block(then_block)?;
                let then_init = self.init.clone();
                let then_reach = self.reachable;

                self.init = after_cond_init;
                self.reachable = after_cond_reach;
                let (mut eb, else_val) = self.check_value_block(else_block)?;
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
                let ty = then_val.ty.unify_branch(else_val.ty).ok_or_else(|| {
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
                let (scr, arms, ty_opt) = self.check_match(m, true)?;
                let ty = ty_opt.unwrap();
                Ok(TypedExpr {
                    kind: TypedExprKind::MatchExpr {
                        scrutinee: Box::new(scr),
                        arms,
                    },
                    ty,
                    span: expr.span,
                })
            }
        }
    }

    fn check_value_block(
        &mut self,
        block: &Block,
    ) -> Result<(TypedBlock, TypedExpr), CompileError> {
        let mut stmts = Vec::new();
        self.local_scopes.push(HashMap::new());
        self.func_scopes.push(HashMap::new());
        let len = block.stmts.len();
        if len == 0 {
            self.func_scopes.pop();
            self.local_scopes.pop();
            return Err(CompileError::new(
                block.span,
                "expression block cannot be empty",
            ));
        }
        if self.in_global_init && len > 1 {
            self.func_scopes.pop();
            self.local_scopes.pop();
            return Err(CompileError::new(
                block.span,
                "statements are not allowed inside global initializer expressions",
            ));
        }
        for s in &block.stmts[..len - 1] {
            let cs = self.check_stmt(s)?;
            stmts.extend(cs);
        }
        let val_expr = match &block.stmts[len - 1] {
            Stmt::Expr { expr, .. } => self.check_expr(expr, None)?,
            other => {
                self.func_scopes.pop();
                self.local_scopes.pop();
                let _ = other;
                return Err(CompileError::new(
                    block.span,
                    "final item of expression block must be an expression",
                ));
            }
        };
        self.func_scopes.pop();
        self.local_scopes.pop();
        Ok((TypedBlock { stmts }, val_expr))
    }

    fn check_call(
        &mut self,
        name: &str,
        args: &[Expr],
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if self.in_global_init {
            return Err(CompileError::new(
                span,
                "function calls are not allowed in global initializers",
            ));
        }
        if let Some(sig) = self.lookup_func(name) {
            let arg_refs: Vec<&Expr> = args.iter().collect();
            return self.check_call_with_args(&sig, name, &arg_refs, None, span);
        }
        if let Some((_, self_ty, _)) = self.self_var {
            if self.methods.contains_key(&(self_ty, name.to_string())) {
                let self_expr = Expr {
                    kind: ExprKind::Ident("self".to_string()),
                    span,
                };
                return self.check_method_call(&self_expr, name, args, span, false);
            }
        }
        Err(CompileError::new(
            span,
            format!("unknown function '{name}'"),
        ))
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

        // §4.2: Untyped literal checks peer operand's concrete type first!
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

        match op {
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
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
                if lt.ty != Type::Trit || rt.ty != Type::Trit {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`&` / `|` / `xor` / `^` require `trit` operands, found `{}` and `{}`",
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
        if expr.ty.can_implicit_widen(target) {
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

fn stmt_span(stmt: &Stmt) -> Span {
    match stmt {
        Stmt::Binding(b) => b.span,
        Stmt::LocalFunc(f) => f.span,
        Stmt::Assign { span, .. }
        | Stmt::If { span, .. }
        | Stmt::While { span, .. }
        | Stmt::Loop { span, .. }
        | Stmt::Break(span)
        | Stmt::Continue(span)
        | Stmt::Return { span, .. }
        | Stmt::Expr { span, .. } => *span,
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
        TypedExprKind::FieldAccess { base, .. } => extract_global_root(base),
        _ => None,
    }
}

fn collect_expr_globals(expr: &TypedExpr, funcs: &[TypedFunc], out: &mut FuncGlobalSummary) {
    match &expr.kind {
        TypedExprKind::IntConst(_)
        | TypedExprKind::TritConst(_)
        | TypedExprKind::BoolConst(_)
        | TypedExprKind::FloatConst(_) => {}
        TypedExprKind::Var { id, is_global } => {
            if *is_global {
                out.direct_reads.insert(*id);
            }
        }
        TypedExprKind::FieldAccess { base, .. }
        | TypedExprKind::Unary { expr: base, .. }
        | TypedExprKind::Cast { expr: base, .. } => {
            collect_expr_globals(base, funcs, out);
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
        TypedExprKind::Cmp3 { lhs, rhs } | TypedExprKind::Binary { lhs, rhs, .. } => {
            collect_expr_globals(lhs, funcs, out);
            collect_expr_globals(rhs, funcs, out);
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
        TypedExprKind::MatchExpr { scrutinee, arms } => {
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
                if target.is_global {
                    out.direct_writes.insert(target.root);
                }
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
            TypedStmt::Loop { body } => collect_block_globals(body, funcs, out),
            TypedStmt::Match { scrutinee, arms } => {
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
