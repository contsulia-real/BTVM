//! Private dependency & local type-closure analysis for `.tlib`/`.dyna` stubs.

use std::collections::{HashMap, HashSet};

use crate::ast::{
    BindingStmt, EnumDecl, FuncDecl, GenericParam, InterfaceDecl, StructDecl, TopItem, TypeArg,
    TypeRef,
};
use crate::lexer::{TokenKind, tokenize};
use crate::module::LoadedModule;
use crate::span::Span;

pub(crate) struct ModuleStubDeps {
    pub needed_types: HashSet<String>,
    pub needed_priv_fns: HashSet<Span>,
    pub needed_priv_globals: HashSet<Span>,
    pub needed_priv_generic_fns: HashSet<Span>,
}

fn slice_span(src: &str, span: Span) -> &str {
    src.get(span.start..span.end).unwrap_or("").trim()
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
        if !s.is_pub || m.is_pub || m.name == "drop" || !s.implements.is_empty() {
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

fn collect_idents(text: &str) -> Vec<String> {
    let mut idents = Vec::new();
    if let Ok(tokens) = tokenize(text) {
        for tok in tokens {
            if let TokenKind::Ident(name) = tok.kind {
                idents.push(name);
            }
        }
    }
    idents
}

pub(crate) fn collect_module_stub_deps(lmod: &LoadedModule) -> ModuleStubDeps {
    let mut type_decls: HashMap<&str, &TopItem> = HashMap::new();
    let mut priv_funcs: HashMap<&str, Vec<&FuncDecl>> = HashMap::new();
    let mut priv_globals: HashMap<&str, &BindingStmt> = HashMap::new();

    for item in &lmod.program.items {
        match item {
            TopItem::Struct(s) => {
                type_decls.insert(&s.name, item);
            }
            TopItem::Enum(e) => {
                type_decls.insert(&e.name, item);
            }
            TopItem::Interface(i) => {
                type_decls.insert(&i.name, item);
            }
            TopItem::TypeAlias(ta) => {
                type_decls.insert(&ta.name, item);
            }
            TopItem::Func(f) if !f.is_pub && f.receiver.is_none() => {
                priv_funcs.entry(&f.name).or_default().push(f);
            }
            TopItem::Binding(b) if !b.is_pub => {
                priv_globals.insert(&b.name, b);
            }
            _ => {}
        }
    }

    let mut type_queue: Vec<String> = Vec::new();
    let mut template_worklist: Vec<Span> = Vec::new();
    let mut seen_template_spans: HashSet<Span> = HashSet::new();

    for item in &lmod.program.items {
        match item {
            TopItem::Struct(s) if s.is_pub => {
                collect_struct_type_refs(s, &mut type_queue);
                if !s.generics.is_empty() && seen_template_spans.insert(s.span) {
                    template_worklist.push(s.span);
                } else {
                    for m in &s.methods {
                        if !m.generics.is_empty() && m.is_pub && seen_template_spans.insert(m.span)
                        {
                            template_worklist.push(m.span);
                        }
                    }
                }
            }
            TopItem::Enum(e) if e.is_pub => {
                collect_enum_type_refs(e, &mut type_queue);
                if !e.generics.is_empty() && seen_template_spans.insert(e.span) {
                    template_worklist.push(e.span);
                }
            }
            TopItem::Interface(i) if i.is_pub => {
                collect_iface_type_refs(i, &mut type_queue);
                if !i.generics.is_empty() && seen_template_spans.insert(i.span) {
                    template_worklist.push(i.span);
                }
            }
            TopItem::TypeAlias(ta) if ta.is_pub => {
                collect_type_ref_names(&ta.target, &mut type_queue);
                if !ta.generics.is_empty() && seen_template_spans.insert(ta.span) {
                    template_worklist.push(ta.span);
                }
            }
            TopItem::Extend(ext) if ext.is_pub => {
                collect_type_ref_names(&ext.target, &mut type_queue);
                collect_type_ref_names(&ext.iface, &mut type_queue);
                for m in &ext.methods {
                    collect_func_type_refs(m, &mut type_queue);
                }
                if !ext.generics.is_empty() && seen_template_spans.insert(ext.span) {
                    template_worklist.push(ext.span);
                }
            }
            TopItem::Func(f) if f.is_pub => {
                collect_func_type_refs(f, &mut type_queue);
                if !f.generics.is_empty() && seen_template_spans.insert(f.span) {
                    template_worklist.push(f.span);
                }
            }
            TopItem::Binding(b) if b.is_pub => {
                if let Some(ty) = &b.ty {
                    collect_type_ref_names(ty, &mut type_queue);
                }
            }
            _ => {}
        }
    }

    let mut needed_types = HashSet::new();
    let mut needed_priv_fns = HashSet::new();
    let mut needed_priv_globals = HashSet::new();
    let mut needed_priv_generic_fns = HashSet::new();

    while !template_worklist.is_empty() || !type_queue.is_empty() {
        while let Some(span) = template_worklist.pop() {
            for ident in collect_idents(slice_span(&lmod.source, span)) {
                if let Some(funcs) = priv_funcs.get(ident.as_str()) {
                    for f in funcs {
                        if !f.generics.is_empty() {
                            if needed_priv_generic_fns.insert(f.span)
                                && seen_template_spans.insert(f.span)
                            {
                                template_worklist.push(f.span);
                            }
                        } else if needed_priv_fns.insert(f.span) {
                            collect_func_type_refs(f, &mut type_queue);
                        }
                    }
                }
                if let Some(b) = priv_globals.get(ident.as_str())
                    && needed_priv_globals.insert(b.span)
                    && let Some(ty) = &b.ty
                {
                    collect_type_ref_names(ty, &mut type_queue);
                }
                if type_decls.contains_key(ident.as_str()) {
                    type_queue.push(ident);
                }
            }
        }

        while let Some(name) = type_queue.pop() {
            if !needed_types.insert(name.clone()) {
                continue;
            }
            if let Some(&item) = type_decls.get(name.as_str()) {
                match item {
                    TopItem::Struct(s) => {
                        collect_struct_type_refs(s, &mut type_queue);
                        if !s.generics.is_empty() {
                            if seen_template_spans.insert(s.span) {
                                template_worklist.push(s.span);
                            }
                        } else if !s.is_pub {
                            for m in &s.methods {
                                if !m.generics.is_empty() {
                                    if seen_template_spans.insert(m.span) {
                                        template_worklist.push(m.span);
                                    }
                                } else {
                                    needed_priv_fns.insert(m.span);
                                }
                            }
                        }
                    }
                    TopItem::Enum(e) => {
                        collect_enum_type_refs(e, &mut type_queue);
                        if !e.generics.is_empty() && seen_template_spans.insert(e.span) {
                            template_worklist.push(e.span);
                        }
                    }
                    TopItem::Interface(i) => {
                        collect_iface_type_refs(i, &mut type_queue);
                        if !i.generics.is_empty() && seen_template_spans.insert(i.span) {
                            template_worklist.push(i.span);
                        }
                    }
                    TopItem::TypeAlias(ta) => {
                        collect_type_ref_names(&ta.target, &mut type_queue);
                        if !ta.generics.is_empty() && seen_template_spans.insert(ta.span) {
                            template_worklist.push(ta.span);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    ModuleStubDeps {
        needed_types,
        needed_priv_fns,
        needed_priv_globals,
        needed_priv_generic_fns,
    }
}
