//! AST interface header & generic template stub generation for `.tlib` archives.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use tasm::tlib::{StubKind, TlibStub};

use crate::ast::{
    BindingStmt, EnumDecl, ExtendDecl, FuncDecl, GenericParam, InterfaceDecl, Mutability,
    SelfParam, StructDecl, TopItem, TypeArg, TypeRef, UseDecl, UseKind,
};
use crate::lexer::{TokenKind, tokenize};
use crate::module::{LoadedGraph, LoadedModule, ModuleId};
use crate::span::Span;

use super::LibExportPlan;

fn slice_span(src: &str, span: Span) -> &str {
    src.get(span.start..span.end).unwrap_or("").trim()
}

fn format_type_ref(ty: &TypeRef) -> String {
    if let Some(elems) = &ty.tuple_elems {
        let parts: Vec<String> = elems.iter().map(format_type_ref).collect();
        return if parts.len() == 1 {
            format!("({},)", parts[0])
        } else {
            format!("({})", parts.join(", "))
        };
    }
    if let Some(sig) = &ty.func_sig {
        let mut out = String::new();
        if ty.is_var {
            out.push_str("var ");
        }
        out.push_str("func(");
        for (idx, (mode, pty)) in sig.params.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            match mode {
                crate::ast::ParamMode::Val => {}
                crate::ast::ParamMode::Var => out.push_str("var "),
                crate::ast::ParamMode::Move => out.push_str("move "),
            }
            out.push_str(&format_type_ref(pty));
        }
        out.push_str(") -> ");
        out.push_str(&format_type_ref(&sig.ret));
        return out;
    }
    let mut out = String::new();
    if ty.is_var {
        out.push_str("var ");
    }
    out.push_str(&ty.path.join("."));
    if !ty.generics.is_empty() {
        out.push('<');
        for (idx, arg) in ty.generics.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            match arg {
                TypeArg::Type(t) => out.push_str(&format_type_ref(t)),
                TypeArg::ConstInt(n, _) => write!(out, "{n}").unwrap(),
            }
        }
        out.push('>');
    }
    if ty.nullable {
        out.push('?');
    }
    out
}

fn format_generic_params(src: &str, generics: &[GenericParam]) -> String {
    let mut out = String::from("<");
    for (idx, gp) in generics.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        let span = match gp {
            GenericParam::Type { span, .. } | GenericParam::Const { span, .. } => *span,
        };
        out.push_str(slice_span(src, span));
    }
    out.push('>');
    out
}

fn format_func_sig(
    src: &str,
    f: &FuncDecl,
    include_pub: bool,
    override_receiver: Option<&str>,
) -> String {
    let mut out = String::new();
    if include_pub && f.is_pub {
        out.push_str("pub ");
    }
    out.push_str("func ");
    if let Some(recv_name) = override_receiver {
        out.push_str(recv_name);
        out.push('.');
    } else if let Some(recv) = &f.receiver {
        out.push_str(&format_type_ref(recv));
        out.push('.');
    }
    out.push_str(&f.name);
    if !f.generics.is_empty() {
        out.push_str(&format_generic_params(src, &f.generics));
    }
    out.push('(');
    let mut first = true;
    if let Some(sp) = f.self_param {
        out.push_str(match sp {
            SelfParam::Val => "self",
            SelfParam::Var => "var self",
            SelfParam::Move => "move self",
        });
        first = false;
    }
    for p in &f.params {
        if !first {
            out.push_str(", ");
        }
        first = false;
        out.push_str(slice_span(src, p.span));
    }
    out.push_str(") -> ");
    out.push_str(slice_span(src, f.return_type.span));
    out
}

fn format_extern_suffix(sym: &str, abi_fp: i64, is_dyna: bool) -> String {
    let kw = if is_dyna { "extern dyna" } else { "extern" };
    format!(" {kw} \"{}\" {}", sym.escape_default(), abi_fp)
}

fn collect_type_ref_names(ty: &TypeRef, out: &mut Vec<String>) {
    if let Some(elems) = &ty.tuple_elems {
        for el in elems {
            collect_type_ref_names(el, out);
        }
        return;
    }
    if let Some(sig) = &ty.func_sig {
        for (_, pty) in &sig.params {
            collect_type_ref_names(pty, out);
        }
        collect_type_ref_names(&sig.ret, out);
        return;
    }
    if let Some(name) = ty.single_name() {
        out.push(name.to_string());
    }
    for arg in &ty.generics {
        if let TypeArg::Type(inner) = arg {
            collect_type_ref_names(inner, out);
        }
    }
}

fn collect_func_type_refs(f: &FuncDecl, out: &mut Vec<String>) {
    for gp in &f.generics {
        match gp {
            GenericParam::Type { bounds, .. } => {
                for b in bounds {
                    collect_type_ref_names(b, out);
                }
            }
            GenericParam::Const { ty: Some(t), .. } => collect_type_ref_names(t, out),
            GenericParam::Const { ty: None, .. } => {}
        }
    }
    if let Some(recv) = &f.receiver {
        collect_type_ref_names(recv, out);
    }
    for p in &f.params {
        collect_type_ref_names(&p.ty, out);
    }
    collect_type_ref_names(&f.return_type, out);
}

fn collect_struct_type_refs(s: &StructDecl, out: &mut Vec<String>) {
    for gp in &s.generics {
        if let GenericParam::Type { bounds, .. } = gp {
            for b in bounds {
                collect_type_ref_names(b, out);
            }
        }
    }
    for imp in &s.implements {
        collect_type_ref_names(imp, out);
    }
    for f in &s.fields {
        collect_type_ref_names(&f.ty, out);
    }
    for m in &s.methods {
        if m.is_pub || m.name == "drop" || !s.implements.is_empty() {
            collect_func_type_refs(m, out);
        }
    }
}

fn collect_enum_type_refs(e: &EnumDecl, out: &mut Vec<String>) {
    for gp in &e.generics {
        if let GenericParam::Type { bounds, .. } = gp {
            for b in bounds {
                collect_type_ref_names(b, out);
            }
        }
    }
    for imp in &e.implements {
        collect_type_ref_names(imp, out);
    }
    for v in &e.variants {
        for f in &v.fields {
            collect_type_ref_names(&f.ty, out);
        }
    }
}

fn collect_iface_type_refs(iface: &InterfaceDecl, out: &mut Vec<String>) {
    for gp in &iface.generics {
        if let GenericParam::Type { bounds, .. } = gp {
            for b in bounds {
                collect_type_ref_names(b, out);
            }
        }
    }
    for sup in &iface.supers {
        collect_type_ref_names(sup, out);
    }
    for m in &iface.methods {
        for p in &m.params {
            collect_type_ref_names(&p.ty, out);
        }
        collect_type_ref_names(&m.return_type, out);
    }
}

fn collect_needed_local_types(lmod: &LoadedModule) -> HashSet<String> {
    let mut decls: HashMap<&str, &TopItem> = HashMap::new();
    for item in &lmod.program.items {
        match item {
            TopItem::Struct(s) => {
                decls.insert(&s.name, item);
            }
            TopItem::Enum(e) => {
                decls.insert(&e.name, item);
            }
            TopItem::Interface(i) => {
                decls.insert(&i.name, item);
            }
            TopItem::TypeAlias(ta) => {
                decls.insert(&ta.name, item);
            }
            _ => {}
        }
    }

    let mut queue = Vec::new();
    for item in &lmod.program.items {
        match item {
            TopItem::Struct(s) if s.is_pub => collect_struct_type_refs(s, &mut queue),
            TopItem::Enum(e) if e.is_pub => collect_enum_type_refs(e, &mut queue),
            TopItem::Interface(i) if i.is_pub => collect_iface_type_refs(i, &mut queue),
            TopItem::TypeAlias(ta) if ta.is_pub => collect_type_ref_names(&ta.target, &mut queue),
            TopItem::Extend(ext) if ext.is_pub => {
                collect_type_ref_names(&ext.target, &mut queue);
                collect_type_ref_names(&ext.iface, &mut queue);
                for m in &ext.methods {
                    collect_func_type_refs(m, &mut queue);
                }
            }
            TopItem::Func(f) if f.is_pub => collect_func_type_refs(f, &mut queue),
            TopItem::Binding(b) if b.is_pub => {
                if let Some(ty) = &b.ty {
                    collect_type_ref_names(ty, &mut queue);
                }
            }
            _ => {}
        }
    }

    let mut needed = HashSet::new();
    while let Some(name) = queue.pop() {
        if !needed.insert(name.clone()) {
            continue;
        }
        if let Some(&item) = decls.get(name.as_str()) {
            match item {
                TopItem::Struct(s) => collect_struct_type_refs(s, &mut queue),
                TopItem::Enum(e) => collect_enum_type_refs(e, &mut queue),
                TopItem::Interface(i) => collect_iface_type_refs(i, &mut queue),
                TopItem::TypeAlias(ta) => collect_type_ref_names(&ta.target, &mut queue),
                _ => {}
            }
        }
    }
    needed
}

fn func_extern_for(
    mod_id: ModuleId,
    f: &FuncDecl,
    func_by_span: &HashMap<(ModuleId, Span), (String, i64)>,
    default_is_dyna: bool,
) -> Option<(String, i64, bool)> {
    if let Some(ext) = &f.extern_link {
        Some((
            ext.symbol.clone(),
            ext.abi_fingerprint,
            ext.dyna_dep.is_some(),
        ))
    } else {
        func_by_span
            .get(&(mod_id, f.span))
            .map(|(sym, abi)| (sym.clone(), *abi, default_is_dyna))
    }
}

fn emit_binding_stub(
    src: &str,
    mod_id: ModuleId,
    b: &BindingStmt,
    global_by_span: &HashMap<(ModuleId, Span), (String, i64)>,
    default_is_dyna: bool,
    headers: &mut String,
) {
    if !b.is_pub {
        return;
    }
    let Some(ty) = &b.ty else {
        return;
    };
    let link = if let Some(ext) = &b.extern_link {
        Some((
            ext.symbol.clone(),
            ext.abi_fingerprint,
            ext.dyna_dep.is_some(),
        ))
    } else {
        global_by_span
            .get(&(mod_id, b.span))
            .map(|(sym, abi)| (sym.clone(), *abi, default_is_dyna))
    };
    let Some((sym, abi, is_dyna)) = link else {
        return;
    };
    let kw = match b.mutability {
        Mutability::Val => "val",
        Mutability::Var => "var",
    };
    writeln!(
        headers,
        "pub {kw} {}: {}{}",
        b.name,
        slice_span(src, ty.span),
        format_extern_suffix(&sym, abi, is_dyna)
    )
    .unwrap();
}

fn emit_struct_stub(
    lmod: &LoadedModule,
    s: &StructDecl,
    needed_local: &HashSet<String>,
    func_by_span: &HashMap<(ModuleId, Span), (String, i64)>,
    default_is_dyna: bool,
    headers: &mut String,
    generics: &mut String,
) {
    let visible_type = s.is_pub || needed_local.contains(&s.name);
    if !visible_type {
        return;
    }
    let src = &lmod.source;
    if !s.generics.is_empty() {
        writeln!(generics, "{}\n", slice_span(src, s.span)).unwrap();
        return;
    }

    if s.is_pub {
        write!(headers, "pub ").unwrap();
    }
    write!(headers, "struct {}", s.name).unwrap();
    if !s.implements.is_empty() {
        write!(headers, " : ").unwrap();
        for (idx, imp) in s.implements.iter().enumerate() {
            if idx > 0 {
                write!(headers, " + ").unwrap();
            }
            write!(headers, "{}", slice_span(src, imp.span)).unwrap();
        }
    }
    writeln!(headers, " {{").unwrap();
    for field in &s.fields {
        writeln!(headers, "    {}", slice_span(src, field.span)).unwrap();
    }
    if s.is_pub {
        for m in &s.methods {
            if !m.generics.is_empty() {
                if m.is_pub {
                    let sig = format_func_sig(src, m, true, Some(&s.name));
                    writeln!(generics, "{sig} {}\n", slice_span(src, m.body.span)).unwrap();
                }
                continue;
            }
            if !(m.is_pub || m.name == "drop" || !s.implements.is_empty()) {
                continue;
            }
            if let Some((sym, abi, is_dyna)) =
                func_extern_for(lmod.id, m, func_by_span, default_is_dyna)
            {
                let sig = format_func_sig(src, m, m.is_pub, None);
                writeln!(
                    headers,
                    "    {sig}{}",
                    format_extern_suffix(&sym, abi, is_dyna)
                )
                .unwrap();
            }
        }
    }
    writeln!(headers, "}}\n").unwrap();
}

fn emit_enum_stub(
    lmod: &LoadedModule,
    e: &EnumDecl,
    needed_local: &HashSet<String>,
    headers: &mut String,
    generics: &mut String,
) -> Option<Span> {
    if !(e.is_pub || needed_local.contains(&e.name)) {
        return None;
    }
    let src = &lmod.source;
    if !e.generics.is_empty() {
        writeln!(generics, "{}\n", slice_span(src, e.span)).unwrap();
        return Some(e.span);
    }
    if e.is_pub {
        write!(headers, "pub ").unwrap();
    }
    write!(headers, "enum {}", e.name).unwrap();
    if !e.implements.is_empty() {
        write!(headers, " : ").unwrap();
        for (idx, imp) in e.implements.iter().enumerate() {
            if idx > 0 {
                write!(headers, " + ").unwrap();
            }
            write!(headers, "{}", slice_span(src, imp.span)).unwrap();
        }
    }
    writeln!(headers, " {{").unwrap();
    for v in &e.variants {
        writeln!(headers, "    {}", slice_span(src, v.span)).unwrap();
    }
    writeln!(headers, "}}\n").unwrap();
    None
}

fn emit_extend_stub(
    lmod: &LoadedModule,
    ext: &ExtendDecl,
    func_by_span: &HashMap<(ModuleId, Span), (String, i64)>,
    default_is_dyna: bool,
    headers: &mut String,
    generics: &mut String,
) {
    if !ext.is_pub {
        return;
    }
    let src = &lmod.source;
    if !ext.generics.is_empty() {
        writeln!(generics, "{}\n", slice_span(src, ext.span)).unwrap();
        return;
    }
    writeln!(
        headers,
        "pub extend {} : {} {{",
        slice_span(src, ext.target.span),
        slice_span(src, ext.iface.span)
    )
    .unwrap();
    for m in &ext.methods {
        if let Some((sym, abi, is_dyna)) =
            func_extern_for(lmod.id, m, func_by_span, default_is_dyna)
        {
            let sig = format_func_sig(src, m, false, None);
            writeln!(
                headers,
                "    {sig}{}",
                format_extern_suffix(&sym, abi, is_dyna)
            )
            .unwrap();
        }
    }
    writeln!(headers, "}}\n").unwrap();
}

pub(super) fn build_tlib_stubs(
    graph: &LoadedGraph,
    plan: &LibExportPlan,
    func_by_span: &HashMap<(ModuleId, Span), (String, i64)>,
    global_by_span: &HashMap<(ModuleId, Span), (String, i64)>,
) -> Vec<TlibStub> {
    build_stubs_with_mode(graph, plan, func_by_span, global_by_span, false)
}

fn collect_stub_idents(headers: &str, generics: &str) -> HashSet<String> {
    let mut idents = HashSet::new();
    for chunk in [headers, generics] {
        if chunk.trim().is_empty() {
            continue;
        }
        if let Ok(tokens) = tokenize(chunk) {
            for tok in tokens {
                if let TokenKind::Ident(name) = tok.kind {
                    idents.insert(name);
                }
            }
        }
    }
    idents
}

fn should_keep_use_stub(u: &UseDecl, idents: &HashSet<String>) -> bool {
    if u.is_pub {
        return true;
    }
    match &u.kind {
        UseKind::Path { alias } => {
            let bound = alias
                .as_deref()
                .or_else(|| u.path.last().map(String::as_str))
                .unwrap_or("");
            idents.contains(bound)
        }
        UseKind::Group(items) => items
            .iter()
            .any(|it| idents.contains(it.alias.as_deref().unwrap_or(&it.name))),
        UseKind::Glob => true,
    }
}

pub(super) fn build_stubs_with_mode(
    graph: &LoadedGraph,
    plan: &LibExportPlan,
    func_by_span: &HashMap<(ModuleId, Span), (String, i64)>,
    global_by_span: &HashMap<(ModuleId, Span), (String, i64)>,
    is_dyna: bool,
) -> Vec<TlibStub> {
    let _ = plan;
    let root_pkg = graph.modules[graph.entry_id.0].pkg_id;
    let mut stubs = Vec::new();
    for lmod in &graph.modules {
        if lmod.pkg_id != root_pkg {
            continue;
        }
        let needed_local = collect_needed_local_types(lmod);
        let src = &lmod.source;
        let mut uses: Vec<&UseDecl> = Vec::new();
        let mut decl_headers = String::new();
        let mut generics = String::new();
        let mut generic_enum_spans: Vec<Span> = Vec::new();

        for item in &lmod.program.items {
            match item {
                TopItem::Use(u) => uses.push(u),
                TopItem::Struct(s) => {
                    emit_struct_stub(
                        lmod,
                        s,
                        &needed_local,
                        func_by_span,
                        is_dyna,
                        &mut decl_headers,
                        &mut generics,
                    );
                }
                TopItem::Enum(e) => {
                    if let Some(sp) =
                        emit_enum_stub(lmod, e, &needed_local, &mut decl_headers, &mut generics)
                    {
                        generic_enum_spans.push(sp);
                    }
                }
                TopItem::Interface(i) => {
                    if i.is_pub || needed_local.contains(&i.name) {
                        if !i.generics.is_empty() {
                            writeln!(generics, "{}\n", slice_span(src, i.span)).unwrap();
                        } else {
                            writeln!(decl_headers, "{}\n", slice_span(src, i.span)).unwrap();
                        }
                    }
                }
                TopItem::Extend(ext) => {
                    emit_extend_stub(
                        lmod,
                        ext,
                        func_by_span,
                        is_dyna,
                        &mut decl_headers,
                        &mut generics,
                    );
                }
                TopItem::Func(f) => {
                    let inside_generic_enum = generic_enum_spans
                        .iter()
                        .any(|sp| f.span.start >= sp.start && f.span.end <= sp.end);
                    if inside_generic_enum || !f.is_pub {
                        continue;
                    }
                    if !f.generics.is_empty() {
                        writeln!(generics, "{}\n", slice_span(src, f.span)).unwrap();
                    } else if let Some((sym, abi, link_is_dyna)) =
                        func_extern_for(lmod.id, f, func_by_span, is_dyna)
                    {
                        let sig = format_func_sig(src, f, true, None);
                        writeln!(
                            decl_headers,
                            "{sig}{}",
                            format_extern_suffix(&sym, abi, link_is_dyna)
                        )
                        .unwrap();
                    }
                }
                TopItem::Binding(b) => {
                    emit_binding_stub(src, lmod.id, b, global_by_span, is_dyna, &mut decl_headers);
                }
                TopItem::TypeAlias(ta) => {
                    if ta.is_pub || needed_local.contains(&ta.name) {
                        if !ta.generics.is_empty() {
                            writeln!(generics, "{}\n", slice_span(src, ta.span)).unwrap();
                        } else {
                            writeln!(decl_headers, "{}\n", slice_span(src, ta.span)).unwrap();
                        }
                    }
                }
            }
        }

        let stub_idents = collect_stub_idents(&decl_headers, &generics);
        let mut headers = String::new();
        for u in uses {
            if should_keep_use_stub(u, &stub_idents) {
                writeln!(headers, "{}", slice_span(src, u.span)).unwrap();
            }
        }
        if !headers.is_empty() && !decl_headers.is_empty() {
            headers.push('\n');
        }
        headers.push_str(&decl_headers);

        let module_path = if lmod.id == graph.entry_id {
            vec!["lib".to_string()]
        } else {
            lmod.path.clone()
        };
        stubs.push(TlibStub {
            module_path: module_path.clone(),
            kind: StubKind::InterfaceHeader,
            content: headers,
        });
        if !generics.trim().is_empty() {
            stubs.push(TlibStub {
                module_path,
                kind: StubKind::GenericTemplate,
                content: generics,
            });
        }
    }
    stubs
}
