//! AST / token walking helpers to extract exact identifier spans, declarations, and locals.

use std::collections::HashMap;

use tril::ast::{
    Block, ElseBranch, EnumDecl, Expr, ExprKind, FuncDecl, InterfaceDecl, MatchBody, Mutability,
    Program, Stmt, StructDecl, TopItem, UseDecl, UseKind,
};
use tril::lexer::{Kw, Token, TokenKind};
use tril::span::Span;

use super::docs::{
    extract_leading_doc_comment, format_binding_summary, format_enum_summary, format_func_sig,
    format_generics, format_iface_method_sig, format_interface_summary, format_struct_summary,
    format_type_alias, format_type_ref,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SymbolKindTag {
    Function = 12,
    Method = 6,
    Struct = 23,
    Enum = 10,
    EnumMember = 22,
    Interface = 11,
    Field = 8,
    Variable = 13,
    Constant = 14,
    TypeParameter = 26,
}

#[derive(Clone, Debug)]
pub struct DeclSymbol {
    pub name: String,
    pub container: Option<String>,
    pub kind: SymbolKindTag,
    pub is_pub: bool,
    pub detail: String,
    pub doc: Option<String>,
    pub full_span: Span,
    pub name_span: Span,
    pub children: Vec<DeclSymbol>,
    /// Parameter labels (for functions/methods signature help).
    pub params: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct LocalSymbol {
    pub name: String,
    pub ty: Option<String>,
    pub is_var: bool,
    pub is_param: bool,
    pub name_span: Span,
    pub scope_span: Span,
}

#[derive(Clone, Debug)]
pub enum ImportTarget {
    Module { path: Vec<String> },
    Symbol { path: Vec<String>, item: String },
    Glob { path: Vec<String> },
}

#[derive(Clone, Debug)]
pub struct ImportEntry {
    pub local_name: String,
    pub target: ImportTarget,
    pub span: Span,
}

/// Finds the exact `Span` of an identifier `target` within `within` using already lexed tokens.
pub fn find_ident_span(tokens: &[Token], target: &str, within: Span) -> Span {
    for tok in tokens {
        if tok.span.start < within.start {
            continue;
        }
        if tok.span.start > within.end && within.end > within.start {
            break;
        }
        if let TokenKind::Ident(name) = &tok.kind
            && name == target
        {
            return tok.span;
        }
    }
    within
}

/// Collects `ExtendDecl` receiver names so method hovers/completions can attach them to types.
pub struct ParsedModuleInfo {
    pub decls: Vec<DeclSymbol>,
    pub extend_methods: Vec<(String, DeclSymbol)>,
    pub locals: Vec<LocalSymbol>,
    pub imports: Vec<ImportEntry>,
}

pub fn extract_module_info(
    program: &Program,
    source: &str,
    tokens: &[Token],
    inferred_fn_locals: &HashMap<(String, usize), HashMap<String, String>>,
) -> ParsedModuleInfo {
    let mut decls = Vec::new();
    let mut extend_methods = Vec::new();
    let mut locals = Vec::new();
    let mut imports = Vec::new();

    for item in &program.items {
        match item {
            TopItem::Use(u) => collect_use(u, &mut imports),
            TopItem::Func(f) => {
                let d = build_func_decl(f, None, source, tokens, inferred_fn_locals, &mut locals);
                decls.push(d);
            }
            TopItem::Struct(s) => {
                decls.push(build_struct_decl(
                    s,
                    source,
                    tokens,
                    inferred_fn_locals,
                    &mut locals,
                ));
            }
            TopItem::Enum(e) => {
                decls.push(build_enum_decl(e, source, tokens));
            }
            TopItem::Interface(iface) => {
                decls.push(build_interface_decl(iface, source, tokens));
            }
            TopItem::Extend(ext) => {
                let target_name = format_type_ref(&ext.target);
                let iface_name = format_type_ref(&ext.iface);
                let mut children = Vec::new();
                for m in &ext.methods {
                    let mut ms = build_func_decl(
                        m,
                        Some(&target_name),
                        source,
                        tokens,
                        inferred_fn_locals,
                        &mut locals,
                    );
                    ms.kind = SymbolKindTag::Method;
                    extend_methods.push((target_name.clone(), ms.clone()));
                    children.push(ms);
                }
                let label = format!("extend {target_name}: {iface_name}");
                let name_span = find_ident_span(
                    tokens,
                    ext.target.single_name().unwrap_or(&target_name),
                    ext.span,
                );
                let mut full_span = ext.span.merge(name_span);
                for ch in &children {
                    full_span = full_span.merge(ch.full_span);
                }
                decls.push(DeclSymbol {
                    name: label,
                    container: None,
                    kind: SymbolKindTag::Interface,
                    is_pub: ext.is_pub,
                    detail: format!("extend {target_name}: {iface_name}"),
                    doc: extract_leading_doc_comment(source, ext.span),
                    full_span,
                    name_span,
                    children,
                    params: Vec::new(),
                });
            }
            TopItem::TypeAlias(alias) => {
                let name_span = find_ident_span(tokens, &alias.name, alias.span);
                decls.push(DeclSymbol {
                    name: alias.name.clone(),
                    container: None,
                    kind: SymbolKindTag::TypeParameter,
                    is_pub: alias.is_pub,
                    detail: format_type_alias(alias),
                    doc: extract_leading_doc_comment(source, alias.span),
                    full_span: alias.span,
                    name_span,
                    children: Vec::new(),
                    params: Vec::new(),
                });
            }
            TopItem::Binding(b) => {
                let name_span = find_ident_span(tokens, &b.name, b.span);
                decls.push(DeclSymbol {
                    name: b.name.clone(),
                    container: None,
                    kind: if b.mutability == Mutability::Val {
                        SymbolKindTag::Constant
                    } else {
                        SymbolKindTag::Variable
                    },
                    is_pub: b.is_pub,
                    detail: format_binding_summary(b, None),
                    doc: extract_leading_doc_comment(source, b.span),
                    full_span: b.span,
                    name_span,
                    children: Vec::new(),
                    params: Vec::new(),
                });
            }
        }
    }

    ParsedModuleInfo {
        decls,
        extend_methods,
        locals,
        imports,
    }
}

fn collect_use(u: &UseDecl, out: &mut Vec<ImportEntry>) {
    match &u.kind {
        UseKind::Path { alias } => {
            if let Some(last) = u.path.last() {
                let local_name = alias.clone().unwrap_or_else(|| last.clone());
                out.push(ImportEntry {
                    local_name,
                    target: ImportTarget::Module {
                        path: u.path.clone(),
                    },
                    span: u.span,
                });
            }
        }
        UseKind::Group(items) => {
            for item in items {
                let local_name = item.alias.clone().unwrap_or_else(|| item.name.clone());
                out.push(ImportEntry {
                    local_name,
                    target: ImportTarget::Symbol {
                        path: u.path.clone(),
                        item: item.name.clone(),
                    },
                    span: item.span,
                });
            }
        }
        UseKind::Glob => {
            out.push(ImportEntry {
                local_name: "*".into(),
                target: ImportTarget::Glob {
                    path: u.path.clone(),
                },
                span: u.span,
            });
        }
    }
}

fn build_func_decl(
    f: &FuncDecl,
    container: Option<&str>,
    source: &str,
    tokens: &[Token],
    inferred_fn_locals: &HashMap<(String, usize), HashMap<String, String>>,
    locals: &mut Vec<LocalSymbol>,
) -> DeclSymbol {
    let name_span = find_ident_span(tokens, &f.name, f.span);
    let body_scope = f.body.span;
    let inferred = inferred_fn_locals
        .get(&(f.name.clone(), f.span.line))
        .or_else(|| {
            inferred_fn_locals
                .iter()
                .find(|((n, _), _)| n == &f.name)
                .map(|(_, m)| m)
        });

    let mut params = Vec::new();
    for p in &f.params {
        let p_ty = format_type_ref(&p.ty);
        params.push(format!("{}: {p_ty}", p.name));
        let p_span = find_ident_span(tokens, &p.name, p.span);
        locals.push(LocalSymbol {
            name: p.name.clone(),
            ty: Some(p_ty),
            is_var: matches!(p.mode, tril::ast::ParamMode::Var),
            is_param: true,
            name_span: p_span,
            scope_span: f.span,
        });
    }
    walk_block(&f.body, body_scope, tokens, inferred, locals);

    let full_span = f.span.merge(f.body.span).merge(name_span);
    DeclSymbol {
        name: f.name.clone(),
        container: container.map(str::to_string),
        kind: if container.is_some() || f.self_param.is_some() || f.receiver.is_some() {
            SymbolKindTag::Method
        } else {
            SymbolKindTag::Function
        },
        is_pub: f.is_pub,
        detail: format_func_sig(f),
        doc: extract_leading_doc_comment(source, f.span),
        full_span,
        name_span,
        children: Vec::new(),
        params,
    }
}

fn build_struct_decl(
    s: &StructDecl,
    source: &str,
    tokens: &[Token],
    inferred_fn_locals: &HashMap<(String, usize), HashMap<String, String>>,
    locals: &mut Vec<LocalSymbol>,
) -> DeclSymbol {
    let mut children = Vec::with_capacity(s.fields.len() + s.methods.len());
    for field in &s.fields {
        let f_span = find_ident_span(tokens, &field.name, field.span);
        let vis = if field.is_pub { "pub " } else { "" };
        let kw = if field.mutability == Mutability::Var {
            "var "
        } else {
            "val "
        };
        children.push(DeclSymbol {
            name: field.name.clone(),
            container: Some(s.name.clone()),
            kind: SymbolKindTag::Field,
            is_pub: field.is_pub,
            detail: format!("{vis}{kw}{}: {}", field.name, format_type_ref(&field.ty)),
            doc: extract_leading_doc_comment(source, field.span),
            full_span: field.span,
            name_span: f_span,
            children: Vec::new(),
            params: Vec::new(),
        });
    }
    for m in &s.methods {
        let mut ms = build_func_decl(m, Some(&s.name), source, tokens, inferred_fn_locals, locals);
        ms.kind = SymbolKindTag::Method;
        children.push(ms);
    }
    let name_span = find_ident_span(tokens, &s.name, s.span);
    let mut full_span = s.span.merge(name_span);
    for ch in &children {
        full_span = full_span.merge(ch.full_span);
    }
    DeclSymbol {
        name: s.name.clone(),
        container: None,
        kind: SymbolKindTag::Struct,
        is_pub: s.is_pub,
        detail: format_struct_summary(s),
        doc: extract_leading_doc_comment(source, s.span),
        full_span,
        name_span,
        children,
        params: Vec::new(),
    }
}

fn build_enum_decl(e: &EnumDecl, source: &str, tokens: &[Token]) -> DeclSymbol {
    let mut children = Vec::with_capacity(e.variants.len());
    for v in &e.variants {
        let mut detail = format!("{}.{}", e.name, v.name);
        if !v.fields.is_empty() {
            let args: Vec<String> = v
                .fields
                .iter()
                .map(|f| format!("{}: {}", f.name, format_type_ref(&f.ty)))
                .collect();
            detail.push('(');
            detail.push_str(&args.join(", "));
            detail.push(')');
        }
        children.push(DeclSymbol {
            name: v.name.clone(),
            container: Some(e.name.clone()),
            kind: SymbolKindTag::EnumMember,
            is_pub: e.is_pub,
            detail,
            doc: extract_leading_doc_comment(source, v.span),
            full_span: v.span,
            name_span: find_ident_span(tokens, &v.name, v.span),
            children: Vec::new(),
            params: v
                .fields
                .iter()
                .map(|f| format!("{}: {}", f.name, format_type_ref(&f.ty)))
                .collect(),
        });
    }
    DeclSymbol {
        name: e.name.clone(),
        container: None,
        kind: SymbolKindTag::Enum,
        is_pub: e.is_pub,
        detail: format_enum_summary(e),
        doc: extract_leading_doc_comment(source, e.span),
        full_span: e.span,
        name_span: find_ident_span(tokens, &e.name, e.span),
        children,
        params: Vec::new(),
    }
}

fn build_interface_decl(i: &InterfaceDecl, source: &str, tokens: &[Token]) -> DeclSymbol {
    let mut children = Vec::with_capacity(i.methods.len());
    for m in &i.methods {
        children.push(DeclSymbol {
            name: m.name.clone(),
            container: Some(i.name.clone()),
            kind: SymbolKindTag::Method,
            is_pub: i.is_pub,
            detail: format_iface_method_sig(&i.name, m),
            doc: extract_leading_doc_comment(source, m.span),
            full_span: m.span,
            name_span: find_ident_span(tokens, &m.name, m.span),
            children: Vec::new(),
            params: m
                .params
                .iter()
                .map(|p| format!("{}: {}", p.name, format_type_ref(&p.ty)))
                .collect(),
        });
    }
    DeclSymbol {
        name: i.name.clone(),
        container: None,
        kind: SymbolKindTag::Interface,
        is_pub: i.is_pub,
        detail: format_interface_summary(i),
        doc: extract_leading_doc_comment(source, i.span),
        full_span: i.span,
        name_span: find_ident_span(tokens, &i.name, i.span),
        children,
        params: Vec::new(),
    }
}

fn walk_block(
    block: &Block,
    scope_span: Span,
    tokens: &[Token],
    inferred: Option<&HashMap<String, String>>,
    locals: &mut Vec<LocalSymbol>,
) {
    for stmt in &block.stmts {
        walk_stmt(stmt, scope_span, tokens, inferred, locals);
    }
}

fn walk_stmt(
    stmt: &Stmt,
    scope_span: Span,
    tokens: &[Token],
    inferred: Option<&HashMap<String, String>>,
    locals: &mut Vec<LocalSymbol>,
) {
    match stmt {
        Stmt::Binding(b) => {
            let ty =
                b.ty.as_ref()
                    .map(format_type_ref)
                    .or_else(|| inferred.and_then(|m| m.get(&b.name).cloned()));
            locals.push(LocalSymbol {
                name: b.name.clone(),
                ty,
                is_var: b.mutability == Mutability::Var,
                is_param: false,
                name_span: find_ident_span(tokens, &b.name, b.span),
                scope_span,
            });
            if let Some(init) = &b.init {
                walk_expr(init, tokens, inferred, locals);
            }
        }
        Stmt::TupleDestruct {
            mutability,
            names,
            init,
            span,
        } => {
            for name in names.iter().flatten() {
                locals.push(LocalSymbol {
                    name: name.clone(),
                    ty: inferred.and_then(|m| m.get(name).cloned()),
                    is_var: *mutability == Mutability::Var,
                    is_param: false,
                    name_span: find_ident_span(tokens, name, *span),
                    scope_span,
                });
            }
            walk_expr(init, tokens, inferred, locals);
        }
        Stmt::For {
            is_var,
            var_name,
            tuple_names,
            iter,
            body,
            span,
        } => {
            walk_expr(iter, tokens, inferred, locals);
            if tuple_names.is_empty() {
                locals.push(LocalSymbol {
                    name: var_name.clone(),
                    ty: inferred.and_then(|m| m.get(var_name).cloned()),
                    is_var: *is_var,
                    is_param: false,
                    name_span: find_ident_span(tokens, var_name, *span),
                    scope_span: body.span,
                });
            } else {
                for n in tuple_names.iter().flatten() {
                    locals.push(LocalSymbol {
                        name: n.clone(),
                        ty: inferred.and_then(|m| m.get(n).cloned()),
                        is_var: *is_var,
                        is_param: false,
                        name_span: find_ident_span(tokens, n, *span),
                        scope_span: body.span,
                    });
                }
            }
            walk_block(body, body.span, tokens, inferred, locals);
        }
        Stmt::LocalFunc(f) => {
            let name_span = find_ident_span(tokens, &f.name, f.span);
            locals.push(LocalSymbol {
                name: f.name.clone(),
                ty: Some(format!("func{}", format_generics(&f.generics))),
                is_var: false,
                is_param: false,
                name_span,
                scope_span,
            });
            walk_block(&f.body, f.body.span, tokens, inferred, locals);
        }
        Stmt::Assign { value, .. } => walk_expr(value, tokens, inferred, locals),
        Stmt::If {
            cond,
            then_block,
            else_branch,
            ..
        } => {
            walk_expr(cond, tokens, inferred, locals);
            walk_block(then_block, then_block.span, tokens, inferred, locals);
            if let Some(eb) = else_branch {
                match eb {
                    ElseBranch::ElseIf(s) => walk_stmt(s, scope_span, tokens, inferred, locals),
                    ElseBranch::Block(b) => walk_block(b, b.span, tokens, inferred, locals),
                }
            }
        }
        Stmt::While { cond, body, .. } => {
            walk_expr(cond, tokens, inferred, locals);
            walk_block(body, body.span, tokens, inferred, locals);
        }
        Stmt::Loop { body, .. } | Stmt::Unsafe { body, .. } => {
            walk_block(body, body.span, tokens, inferred, locals);
        }
        Stmt::Match(m) => {
            walk_expr(&m.scrutinee, tokens, inferred, locals);
            for arm in &m.arms {
                let arm_scope = match &arm.body {
                    MatchBody::Expr(e) => e.span,
                    MatchBody::Block(b) => b.span,
                };
                if let tril::ast::Pattern::Path { bindings, .. } = &arm.pattern {
                    for b in bindings {
                        if let tril::ast::PatternBinding::Ident(n, sp) = b {
                            locals.push(LocalSymbol {
                                name: n.clone(),
                                ty: inferred.and_then(|m| m.get(n).cloned()),
                                is_var: false,
                                is_param: false,
                                name_span: *sp,
                                scope_span: arm_scope,
                            });
                        }
                    }
                }
                match &arm.body {
                    MatchBody::Expr(e) => walk_expr(e, tokens, inferred, locals),
                    MatchBody::Block(b) => walk_block(b, b.span, tokens, inferred, locals),
                }
            }
        }
        Stmt::Return { value: Some(e), .. } | Stmt::Expr { expr: e, .. } => {
            walk_expr(e, tokens, inferred, locals);
        }
        Stmt::Asm(_) | Stmt::Break(_) | Stmt::Continue(_) | Stmt::Return { value: None, .. } => {}
    }
}

fn walk_expr(
    expr: &Expr,
    tokens: &[Token],
    inferred: Option<&HashMap<String, String>>,
    locals: &mut Vec<LocalSymbol>,
) {
    match &expr.kind {
        ExprKind::UnsafeBlock(b) => walk_block(b, b.span, tokens, inferred, locals),
        ExprKind::IfExpr {
            cond,
            then_block,
            else_block,
        } => {
            walk_expr(cond, tokens, inferred, locals);
            walk_block(then_block, then_block.span, tokens, inferred, locals);
            walk_block(else_block, else_block.span, tokens, inferred, locals);
        }
        ExprKind::Match(m) => {
            walk_expr(&m.scrutinee, tokens, inferred, locals);
            for arm in &m.arms {
                match &arm.body {
                    MatchBody::Expr(e) => walk_expr(e, tokens, inferred, locals),
                    MatchBody::Block(b) => walk_block(b, b.span, tokens, inferred, locals),
                }
            }
        }
        ExprKind::Closure { params, body, .. } => {
            let scope = match body {
                tril::ast::ClosureBody::Expr(e) => e.span,
                tril::ast::ClosureBody::Block(b) => b.span,
            };
            for p in params {
                locals.push(LocalSymbol {
                    name: p.name.clone(),
                    ty: p.ty.as_ref().map(format_type_ref),
                    is_var: matches!(p.mode, tril::ast::ParamMode::Var),
                    is_param: true,
                    name_span: p.span,
                    scope_span: scope,
                });
            }
            match body {
                tril::ast::ClosureBody::Expr(e) => walk_expr(e, tokens, inferred, locals),
                tril::ast::ClosureBody::Block(b) => walk_block(b, b.span, tokens, inferred, locals),
            }
        }
        ExprKind::Call { callee, args, .. } => {
            walk_expr(callee, tokens, inferred, locals);
            for a in args {
                walk_expr(a, tokens, inferred, locals);
            }
        }
        ExprKind::MemberCall { target, args, .. } => {
            walk_expr(target, tokens, inferred, locals);
            for a in args {
                walk_expr(a, tokens, inferred, locals);
            }
        }
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::InfixCall { lhs, rhs, .. } => {
            walk_expr(lhs, tokens, inferred, locals);
            walk_expr(rhs, tokens, inferred, locals);
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::Try(inner)
        | ExprKind::Spread(inner)
        | ExprKind::Move(inner)
        | ExprKind::GenericInst { target: inner, .. }
        | ExprKind::MemberAccess { target: inner, .. }
        | ExprKind::PrefixCall { arg: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::VecRepeat { value: inner, .. } => walk_expr(inner, tokens, inferred, locals),
        ExprKind::Index { target, index } => {
            walk_expr(target, tokens, inferred, locals);
            walk_expr(index, tokens, inferred, locals);
        }
        ExprKind::Range { start, end, .. } => {
            walk_expr(start, tokens, inferred, locals);
            walk_expr(end, tokens, inferred, locals);
        }
        ExprKind::VecLit(es) | ExprKind::TupleLit(es) => {
            for e in es {
                walk_expr(e, tokens, inferred, locals);
            }
        }
        ExprKind::StructLit { fields, .. } => {
            for (_, e, _) in fields {
                walk_expr(e, tokens, inferred, locals);
            }
        }
        ExprKind::StringInterp(parts) => {
            for part in parts {
                if let tril::ast::StringInterpPart::Expr(e) = part {
                    walk_expr(e, tokens, inferred, locals);
                }
            }
        }
        ExprKind::Ident(_)
        | ExprKind::IntLit(_)
        | ExprKind::TritLit { .. }
        | ExprKind::FloatLit(_)
        | ExprKind::BoolLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::NullLit => {}
    }
}

pub fn token_is_keyword(tok: &Token) -> Option<Kw> {
    match tok.kind {
        TokenKind::Kw(kw) => Some(kw),
        _ => None,
    }
}
