//! Name resolution, scalar type checking, conversion validation, and definite initialization.

use std::collections::{HashMap, HashSet};

use btvm::core::decode_balanced_int;

use crate::ast::*;
use crate::btf_lit::parse_decimal_btf;
use crate::diag::CompileError;
use crate::hir::*;
use crate::span::Span;
use crate::types::Type;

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

pub fn check_program(program: &Program) -> Result<TypedProgram, CompileError> {
    let mut checker = Checker {
        globals: Vec::new(),
        global_names: HashMap::new(),
        funcs: Vec::new(),
        top_funcs: HashMap::new(),
    };

    // Pass 1: register top-level functions and globals (single value namespace).
    let mut top_func_decls: Vec<(FuncId, &FuncDecl)> = Vec::new();
    let mut top_global_decls: Vec<(VarId, &BindingStmt)> = Vec::new();

    for item in &program.items {
        match item {
            TopItem::Func(decl) => {
                if decl.receiver.is_some() {
                    return Err(CompileError::new(
                        decl.span,
                        "extension methods are deferred to P3-A2",
                    ));
                }
                if checker.top_funcs.contains_key(&decl.name)
                    || checker.global_names.contains_key(&decl.name)
                {
                    return Err(CompileError::new(
                        decl.span,
                        format!("duplicate top-level symbol '{}'", decl.name),
                    ));
                }
                let mut params = Vec::with_capacity(decl.params.len());
                for p in &decl.params {
                    if p.is_var {
                        return Err(CompileError::new(
                            p.span,
                            "`var` parameters are deferred to P3-A2",
                        ));
                    }
                    let ty = resolve_scalar_type(&p.ty)?;
                    params.push((p.is_var, p.name.clone(), ty));
                }
                let ret_ty = resolve_scalar_type(&decl.return_type)?;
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
            TopItem::Binding(bind) => {
                if checker.top_funcs.contains_key(&bind.name)
                    || checker.global_names.contains_key(&bind.name)
                {
                    return Err(CompileError::new(
                        bind.span,
                        format!("duplicate top-level symbol '{}'", bind.name),
                    ));
                }
                let ty = match &bind.ty {
                    Some(tr) => resolve_scalar_type(tr)?,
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
                top_global_decls.push((id, bind));
            }
        }
    }
    let _ = top_global_decls;

    // Verify `main` entrypoint: P3-A1 requires `func main() -> i27`.
    let main_sig = checker.top_funcs.get("main").cloned().ok_or_else(|| {
        CompileError::new(Span::default(), "missing entrypoint `func main() -> i27`")
    })?;
    if !main_sig.params.is_empty() || main_sig.return_type != Type::I27 {
        return Err(CompileError::new(
            Span::default(),
            "P3-A1 entrypoint must have signature `func main() -> i27`",
        ));
    }

    // Pass 2: check every top-level function (and any nested local functions inside it).
    for (id, decl) in top_func_decls {
        let sig = checker.top_funcs[&decl.name].clone();
        checker.check_func_body(id, &sig, decl, &[])?;
    }

    let funcs = checker
        .funcs
        .into_iter()
        .map(|opt| opt.expect("every declared function checked"))
        .collect();

    Ok(TypedProgram {
        globals: checker.globals,
        funcs,
        main_id: main_sig.id,
    })
}

struct Checker {
    globals: Vec<TypedGlobal>,
    global_names: HashMap<String, VarEntry>,
    funcs: Vec<Option<TypedFunc>>,
    top_funcs: HashMap<String, FuncSig>,
}

impl Checker {
    fn check_global_init(&self, expr: &Expr, target: Type) -> Result<TypedExpr, CompileError> {
        // Globals can reference previously declared globals or pure constant expressions.
        let mut fn_ctx = FnChecker {
            globals: &self.global_names,
            all_funcs: &mut Vec::new(),
            top_funcs: &self.top_funcs,
            local_scopes: vec![HashMap::new()],
            func_scopes: vec![HashMap::new()],
            locals: Vec::new(),
            init: InitState::new(),
            return_type: Type::Unit,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: true,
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
    ) -> Result<(), CompileError> {
        let mut func_scopes = outer_funcs.to_vec();
        func_scopes.push(HashMap::new());
        let mut fn_ctx = FnChecker {
            globals: &self.global_names,
            all_funcs: &mut self.funcs,
            top_funcs: &self.top_funcs,
            local_scopes: vec![HashMap::new()],
            func_scopes,
            locals: Vec::new(),
            init: InitState::new(),
            return_type: sig.return_type,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: false,
            symbol_prefix: &sig.symbol,
        };

        let mut param_ids = Vec::with_capacity(sig.params.len());
        for (_, pname, pty) in &sig.params {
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
                is_var: false,
                is_param: true,
            });
            fn_ctx.local_scopes[0].insert(
                pname.clone(),
                VarEntry {
                    id: pid,
                    ty: *pty,
                    is_var: false,
                    is_global: false,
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
    globals: &'a HashMap<String, VarEntry>,
    all_funcs: &'a mut Vec<Option<TypedFunc>>,
    top_funcs: &'a HashMap<String, FuncSig>,
    local_scopes: Vec<HashMap<String, VarEntry>>,
    func_scopes: Vec<HashMap<String, FuncSig>>,
    locals: Vec<TypedVar>,
    init: InitState,
    return_type: Type,
    loop_stack: Vec<LoopFlow>,
    reachable: bool,
    in_global_init: bool,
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

    fn lookup_func(&self, name: &str) -> Option<FuncSig> {
        for scope in self.func_scopes.iter().rev() {
            if let Some(sig) = scope.get(name) {
                return Some(sig.clone());
            }
        }
        self.top_funcs.get(name).cloned()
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

        // First register nested local functions inside this block so mutual/forward local calls work cleanly.
        for stmt in &block.stmts {
            if let Stmt::LocalFunc(decl) = stmt {
                if self.in_global_init {
                    return Err(CompileError::new(
                        decl.span,
                        "local functions are not allowed in global initializers",
                    ));
                }
                if decl.receiver.is_some() {
                    return Err(CompileError::new(
                        decl.span,
                        "extension methods are deferred to P3-A2",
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
                    if p.is_var {
                        return Err(CompileError::new(
                            p.span,
                            "`var` parameters are deferred to P3-A2",
                        ));
                    }
                    params.push((p.is_var, p.name.clone(), resolve_scalar_type(&p.ty)?));
                }
                let ret_ty = resolve_scalar_type(&decl.return_type)?;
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

        // Check nested local function bodies (isolated from outer non-global locals in P3-A1).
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
                    globals: self.globals,
                    all_funcs: self.all_funcs,
                    top_funcs: self.top_funcs,
                    local_scopes: vec![HashMap::new()],
                    func_scopes: self.func_scopes.clone(),
                    locals: Vec::new(),
                    init: InitState::new(),
                    return_type: sig.return_type,
                    loop_stack: Vec::new(),
                    reachable: true,
                    in_global_init: false,
                    symbol_prefix: &sig.symbol.clone(),
                };
                let mut param_ids = Vec::new();
                for (_, pname, pty) in &sig.params {
                    let pid = VarId(nested.locals.len());
                    nested.locals.push(TypedVar {
                        id: pid,
                        name: pname.clone(),
                        ty: *pty,
                        is_var: false,
                        is_param: true,
                    });
                    nested.local_scopes[0].insert(
                        pname.clone(),
                        VarEntry {
                            id: pid,
                            ty: *pty,
                            is_var: false,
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
                    Some(tr) => Some(resolve_scalar_type(tr)?),
                    None => None,
                };
                if explicit_ty == Some(Type::Unit) {
                    return Err(CompileError::new(
                        bind.span,
                        "variables cannot have type `unit`",
                    ));
                }
                let mut out = Vec::new();
                let ty = match (explicit_ty, &bind.init) {
                    (Some(t), Some(init)) => {
                        let e = self.check_expr(init, Some(t))?;
                        let coerced = self.coerce_to(e, t, init.span)?;
                        let id = self.alloc_local(bind, t);
                        self.init.mark_init(id);
                        out.push(TypedStmt::Assign {
                            target: id,
                            is_global: false,
                            value: coerced,
                        });
                        t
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
                        self.init.mark_init(id);
                        out.push(TypedStmt::Assign {
                            target: id,
                            is_global: false,
                            value: e,
                        });
                        t
                    }
                    (Some(t), None) => {
                        self.alloc_local(bind, t);
                        t
                    }
                    (None, None) => {
                        return Err(CompileError::new(
                            bind.span,
                            "uninitialized variable must specify `: Type`",
                        ));
                    }
                };
                let _ = ty;
                Ok(out)
            }
            Stmt::Assign {
                target,
                op,
                value,
                span,
            } => {
                let entry = self.lookup_var(target).cloned().ok_or_else(|| {
                    CompileError::new(*span, format!("unknown variable '{target}'"))
                })?;
                if self.in_global_init && entry.is_global {
                    return Err(CompileError::new(
                        *span,
                        "assignments to globals are not allowed in global initializers",
                    ));
                }
                if *op == AssignOp::Assign {
                    if !entry.is_var && (entry.is_global || self.init.may.contains(&entry.id)) {
                        return Err(CompileError::new(
                            *span,
                            format!("cannot reassign immutable `val` variable '{target}'"),
                        ));
                    }
                    let e = self.check_expr(value, Some(entry.ty))?;
                    let coerced = self.coerce_to(e, entry.ty, *span)?;
                    if self.reachable {
                        if !entry.is_var && self.init.may.contains(&entry.id) {
                            return Err(CompileError::new(
                                *span,
                                format!("cannot reassign immutable `val` variable '{target}'"),
                            ));
                        }
                        self.init.mark_init(entry.id);
                    }
                    Ok(vec![TypedStmt::Assign {
                        target: entry.id,
                        is_global: entry.is_global,
                        value: coerced,
                    }])
                } else {
                    if !entry.is_var {
                        return Err(CompileError::new(
                            *span,
                            format!("cannot compound-assign immutable `val` '{target}'"),
                        ));
                    }
                    if !entry.is_global && !self.init.must.contains(&entry.id) {
                        return Err(CompileError::new(
                            *span,
                            format!("variable '{target}' may be uninitialized before read"),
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
                    let rhs = self.check_expr(value, Some(entry.ty))?;
                    let rhs_coerced = self.coerce_to(rhs, entry.ty, *span)?;
                    if !entry.ty.is_numeric() || (bin_op == BinaryOp::Mod && entry.ty.is_float()) {
                        return Err(CompileError::new(
                            *span,
                            format!("invalid compound assignment on type '{}'", entry.ty.name()),
                        ));
                    }
                    let combined = TypedExpr {
                        kind: TypedExprKind::Binary {
                            op: bin_op,
                            lhs: Box::new(TypedExpr {
                                kind: TypedExprKind::Var {
                                    id: entry.id,
                                    is_global: entry.is_global,
                                },
                                ty: entry.ty,
                                span: *span,
                            }),
                            rhs: Box::new(rhs_coerced),
                        },
                        ty: entry.ty,
                        span: *span,
                    };
                    Ok(vec![TypedStmt::Assign {
                        target: entry.id,
                        is_global: entry.is_global,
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
                        format!("`if` condition must be `bool`, found `{}`", c.ty.name()),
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
                            format!("`while` condition must be `bool`, found `{}`", c.ty.name()),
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
                            format!("expected return value of type `{}`", ty.name()),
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

    fn check_match(
        &mut self,
        m: &MatchNode,
        as_expr: bool,
    ) -> Result<(TypedExpr, Vec<TypedMatchArm>, Option<Type>), CompileError> {
        let scr = self.check_expr(&m.scrutinee, Some(Type::Trit))?;
        if scr.ty != Type::Trit {
            return Err(CompileError::new(
                m.scrutinee.span,
                format!(
                    "P3-A1 supports pure 3-way `trit` constant `match` (found `{}`; predicate/enum match arrives in P3-A2)",
                    scr.ty.name()
                ),
            ));
        }

        let mut seen = [false; 3]; // -1 -> 0, 0 -> 1, +1 -> 2
        let mut saw_wildcard = false;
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
            let pat_val = match &arm.pattern {
                Pattern::Wildcard(_) => {
                    saw_wildcard = true;
                    None
                }
                Pattern::TritLit { value, span } => {
                    let idx = (*value + 1) as usize;
                    if seen[idx] {
                        return Err(CompileError::new(*span, "duplicate trit match arm"));
                    }
                    seen[idx] = true;
                    Some(*value)
                }
                _ => {
                    return Err(CompileError::new(
                        arm.span,
                        "P3-A1 `match` accepts only `0t-`, `0t0`, `0t+`, or `_` patterns",
                    ));
                }
            };

            self.init = after_scr_init.clone();
            self.reachable = after_scr_reach;
            let (body, arm_res) = match &arm.body {
                MatchBody::Expr(e) => {
                    if as_expr {
                        let checked = self.check_expr(e, result_ty)?;
                        result_ty = Some(match result_ty {
                            None => checked.ty,
                            Some(prev) => prev.unify_branch(checked.ty).ok_or_else(|| {
                                CompileError::new(
                                    e.span,
                                    format!(
                                        "match arm type `{}` incompatible with `{}`",
                                        checked.ty.name(),
                                        prev.name()
                                    ),
                                )
                            })?,
                        });
                        (TypedBlock { stmts: Vec::new() }, Some(checked))
                    } else {
                        let checked = self.check_expr(e, None)?;
                        (
                            TypedBlock {
                                stmts: vec![TypedStmt::Expr(checked)],
                            },
                            None,
                        )
                    }
                }
                MatchBody::Block(b) => {
                    if as_expr {
                        return Err(CompileError::new(
                            arm.span,
                            "expression `match` arms must be expressions in P3-A1",
                        ));
                    }
                    let tb = self.check_block(b)?;
                    (tb, None)
                }
            };
            if self.reachable {
                reachable_inits.push(self.init.clone());
            }
            typed_arms.push(TypedMatchArm {
                pattern: pat_val,
                body,
                result: arm_res,
            });
        }

        if !saw_wildcard && !seen.iter().all(|&b| b) {
            return Err(CompileError::new(
                m.span,
                "non-exhaustive `trit` match (must cover `0t-`, `0t0`, `0t+` or include `_`)",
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
                        format!("literal `0t{raw}` out of range for `{}`", ty.name()),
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
                let entry = self.lookup_var(name).cloned().ok_or_else(|| {
                    CompileError::new(expr.span, format!("unknown identifier '{name}'"))
                })?;
                if !entry.is_global && !self.init.must.contains(&entry.id) {
                    return Err(CompileError::new(
                        expr.span,
                        format!("variable '{name}' used before definite initialization"),
                    ));
                }
                Ok(TypedExpr {
                    kind: TypedExprKind::Var {
                        id: entry.id,
                        is_global: entry.is_global,
                    },
                    ty: entry.ty,
                    span: expr.span,
                })
            }
            ExprKind::Unary { op, expr: inner } => {
                let inner_typed = self.check_expr(inner, hint)?;
                match op {
                    UnaryOp::Neg => {
                        if !inner_typed.ty.is_numeric() {
                            return Err(CompileError::new(
                                expr.span,
                                format!("cannot negate `{}`", inner_typed.ty.name()),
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
                                    inner_typed.ty.name()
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
                                format!("`~` requires `trit`, found `{}`", inner_typed.ty.name()),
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
                let tgt = resolve_scalar_type(target)?;
                // `hint` helps untyped literals like `1.5 to f27`? No, cast evaluates inner with None unless untyped!
                // Wait: `1.5 to i27` must parse `1.5` as default f54, NOT i27! Only if target fits literal category?
                // Even cleaner: `check_expr(inner, None)` ensures `1.5` is f54 -> FTOI!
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
                                    from_ty.name(),
                                    tgt.name()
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
                                    from_ty.name(),
                                    tgt.name()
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
                        "indirect function values are not supported in P3-A1",
                    ));
                };
                self.check_call(name, args, expr.span)
            }
            ExprKind::PrefixCall { callee, arg } => {
                self.check_call(callee, std::slice::from_ref(arg.as_ref()), expr.span)
            }
            ExprKind::InfixCall { .. }
            | ExprKind::MemberAccess { .. }
            | ExprKind::MemberCall { .. } => Err(CompileError::new(
                expr.span,
                "methods, extensions, and infix calls on structs/containers are deferred to P3-A2",
            )),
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
                        format!("`if` condition must be `bool`, found `{}`", c.ty.name()),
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
                            then_val.ty.name(),
                            else_val.ty.name()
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
        let sig = self
            .lookup_func(name)
            .ok_or_else(|| CompileError::new(span, format!("unknown function '{name}'")))?;
        if sig.params.len() != args.len() {
            return Err(CompileError::new(
                span,
                format!(
                    "function '{name}' expects {} arguments, found {}",
                    sig.params.len(),
                    args.len()
                ),
            ));
        }
        let mut typed_args = Vec::with_capacity(args.len());
        for (arg, (_, _, pty)) in args.iter().zip(&sig.params) {
            let checked = self.check_expr(arg, Some(*pty))?;
            typed_args.push(self.coerce_to(checked, *pty, arg.span)?);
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
                        lt.ty.name(),
                        rt.ty.name()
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
                            lt.ty.name(),
                            rt.ty.name()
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
                        format!("cannot order `{}` and `{}`", lt.ty.name(), rt.ty.name()),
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
                if (lt.ty == Type::Bool) != (rt.ty == Type::Bool) {
                    return Err(CompileError::new(
                        span,
                        format!(
                            "`bool` cannot be compared with `{}` (strict `bool != trit` isolation)",
                            if lt.ty == Type::Bool {
                                rt.ty.name()
                            } else {
                                lt.ty.name()
                            }
                        ),
                    ));
                }
                let common = lt.ty.unify_numeric(rt.ty).ok_or_else(|| {
                    CompileError::new(
                        span,
                        format!("cannot compare `{}` and `{}`", lt.ty.name(), rt.ty.name()),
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
                            lt.ty.name(),
                            rt.ty.name()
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
                target.name(),
                expr.ty.name()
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
                format!("integer literal {val} out of range for `{}`", ty.name()),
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

fn resolve_scalar_type(tr: &TypeRef) -> Result<Type, CompileError> {
    if !tr.generics.is_empty() || tr.nullable {
        return Err(CompileError::new(
            tr.span,
            "generic and nullable types are deferred to P3-A4/B",
        ));
    }
    Type::from_name(&tr.name).ok_or_else(|| {
        CompileError::new(
            tr.span,
            format!("unknown or unsupported P3-A1 scalar type '{}'", tr.name),
        )
    })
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
