//! Signature help, semantic tokens, member completions, and symbol resolution helpers for `ProjectIndex`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tril::hir::TypedProgram;
use tril::lexer::{Kw, Token, TokenKind};
use tril::span::Span;

use super::docs::{BUILTIN_TYPES, builtin_methods_for_type, format_hir_type};
use super::walk::{DeclSymbol, ImportTarget, LocalSymbol, SymbolKindTag};
use super::{IndexedModule, InferredLocalsByMod, ProjectIndex};
use crate::uri::{LspPosition, LspRange, normalize_path, path_to_uri};

impl ProjectIndex {
    pub fn signature_help(&self, path: &Path, pos: LspPosition) -> Option<Value> {
        let (mod_idx, module) = self.module_for_path(path)?;
        let offset = module.line_index.position_to_offset(&module.source, pos);
        let (callee_expr, active_param) = scan_call_context(&module.source, offset)?;

        let decl = if let Some((recv, member)) = callee_expr.rsplit_once('.') {
            self.resolve_member_symbol(mod_idx, recv.trim(), member.trim(), offset)
                .map(|(_, d)| d)
        } else {
            self.resolve_named_decl(mod_idx, callee_expr.trim())
                .map(|(_, d)| d)
        }?;

        let params_json: Vec<Value> = decl.params.iter().map(|p| json!({ "label": p })).collect();
        Some(json!({
            "signatures": [{
                "label": decl.detail,
                "documentation": decl.doc.as_deref().unwrap_or(""),
                "parameters": params_json,
            }],
            "activeSignature": 0,
            "activeParameter": active_param.min(decl.params.len().saturating_sub(1)),
        }))
    }

    pub fn semantic_tokens(&self, path: &Path) -> Vec<u32> {
        let Some((mod_idx, module)) = self.module_for_path(path) else {
            return Vec::new();
        };
        let mut type_names = HashSet::new();
        let mut enum_names = HashSet::new();
        let mut iface_names = HashSet::new();
        let mut fn_names = HashSet::new();
        let mut ns_names = HashSet::new();

        for d in &module.decls {
            match d.kind {
                SymbolKindTag::Struct | SymbolKindTag::TypeParameter => {
                    type_names.insert(d.name.as_str());
                }
                SymbolKindTag::Enum => {
                    enum_names.insert(d.name.as_str());
                }
                SymbolKindTag::Interface => {
                    iface_names.insert(d.name.as_str());
                }
                SymbolKindTag::Function | SymbolKindTag::Method => {
                    fn_names.insert(d.name.as_str());
                }
                _ => {}
            }
        }
        for imp in &module.imports {
            if matches!(imp.target, ImportTarget::Module { .. }) {
                ns_names.insert(imp.local_name.as_str());
            }
        }

        let mut data = Vec::new();
        let mut prev_line = 0u32;
        let mut prev_char = 0u32;

        for (i, tok) in module.tokens.iter().enumerate() {
            let token_type = match &tok.kind {
                TokenKind::Kw(_) => 12,
                TokenKind::StringLit(_)
                | TokenKind::StringInterpStart(_)
                | TokenKind::StringInterpMid(_)
                | TokenKind::StringInterpEnd(_) => 13,
                TokenKind::IntLit(_) | TokenKind::TritLit { .. } | TokenKind::FloatLit(_) => 14,
                TokenKind::Ident(name) => {
                    if let Some(prev) = i.checked_sub(1).and_then(|k| module.tokens.get(k))
                        && matches!(prev.kind, TokenKind::Dot)
                    {
                        let next_is_paren = module
                            .tokens
                            .get(i + 1)
                            .is_some_and(|nt| matches!(nt.kind, TokenKind::LParen));
                        if next_is_paren { 11 } else { 8 }
                    } else if ns_names.contains(name.as_str()) {
                        0
                    } else if iface_names.contains(name.as_str()) {
                        3
                    } else if enum_names.contains(name.as_str()) {
                        2
                    } else if type_names.contains(name.as_str())
                        || BUILTIN_TYPES.iter().any(|b| b.label == name)
                    {
                        1
                    } else if fn_names.contains(name.as_str())
                        || module
                            .tokens
                            .get(i + 1)
                            .is_some_and(|nt| matches!(nt.kind, TokenKind::LParen))
                        || self
                            .resolve_named_decl(mod_idx, name)
                            .is_some_and(|(_, d)| {
                                matches!(d.kind, SymbolKindTag::Function | SymbolKindTag::Method)
                            })
                    {
                        10
                    } else if let Some(loc) = find_local_at(module, name, tok.span.start) {
                        if loc.is_param { 6 } else { 7 }
                    } else {
                        7
                    }
                }
                _ => continue,
            };

            let range = module.line_index.span_to_range(&module.source, tok.span);
            if range.start.line != range.end.line || range.end.character <= range.start.character {
                continue;
            }
            let delta_line = range.start.line.saturating_sub(prev_line);
            let delta_start = if delta_line == 0 {
                range.start.character.saturating_sub(prev_char)
            } else {
                range.start.character
            };
            let length = range.end.character - range.start.character;
            data.extend_from_slice(&[delta_line, delta_start, length, token_type, 0]);
            prev_line = range.start.line;
            prev_char = range.start.character;
        }
        data
    }

    pub(super) fn find_module_by_path(&self, path: &[String]) -> Option<&IndexedModule> {
        self.by_mod_path
            .get(path)
            .and_then(|ids| ids.first())
            .and_then(|&id| self.modules.get(id))
    }

    pub(super) fn resolve_import_module(
        &self,
        mod_idx: usize,
        local_name: &str,
    ) -> Option<&IndexedModule> {
        let module = self.modules.get(mod_idx)?;
        for imp in &module.imports {
            if imp.local_name == local_name
                && let ImportTarget::Module { path } = &imp.target
            {
                return self.find_module_by_path(path);
            }
        }
        None
    }

    pub(super) fn resolve_named_decl(
        &self,
        mod_idx: usize,
        name: &str,
    ) -> Option<(&IndexedModule, &DeclSymbol)> {
        let module = self.modules.get(mod_idx)?;
        if let Some(d) = module.decls.iter().find(|d| d.name == name) {
            return Some((module, d));
        }
        for d in &module.decls {
            if d.kind == SymbolKindTag::Enum
                && let Some(v) = d.children.iter().find(|v| v.name == name)
            {
                return Some((module, v));
            }
        }
        for imp in &module.imports {
            match &imp.target {
                ImportTarget::Symbol { path, item } if imp.local_name == name => {
                    if let Some(tm) = self.find_module_by_path(path)
                        && let Some(d) = tm.decls.iter().find(|d| d.name == *item)
                    {
                        return Some((tm, d));
                    }
                }
                ImportTarget::Glob { path } => {
                    if let Some(tm) = self.find_module_by_path(path)
                        && let Some(d) = tm.decls.iter().find(|d| d.is_pub && d.name == name)
                    {
                        return Some((tm, d));
                    }
                }
                _ => {}
            }
        }
        None
    }

    pub(super) fn resolve_member_symbol(
        &self,
        mod_idx: usize,
        recv: &str,
        member: &str,
        offset: usize,
    ) -> Option<(&IndexedModule, &DeclSymbol)> {
        if let Some(target_mod) = self.resolve_import_module(mod_idx, recv)
            && let Some(d) = target_mod.decls.iter().find(|d| d.name == member)
        {
            return Some((target_mod, d));
        }
        if let Some((tm, decl)) = self.resolve_named_decl(mod_idx, recv)
            && let Some(ch) = decl.children.iter().find(|c| c.name == member)
        {
            return Some((tm, ch));
        }
        let module = self.modules.get(mod_idx)?;
        let ty_name = find_local_at(module, recv, offset).and_then(|l| l.ty.as_deref())?;
        let base_ty = base_type_name(ty_name);
        if let Some((tm, decl)) = self.resolve_named_decl(mod_idx, base_ty)
            && let Some(ch) = decl.children.iter().find(|c| c.name == member)
        {
            return Some((tm, ch));
        }
        for m in &self.modules {
            if let Some((_, d)) = m
                .extend_methods
                .iter()
                .find(|(t, d)| base_type_name(t) == base_ty && d.name == member)
            {
                return Some((m, d));
            }
        }
        None
    }

    pub(super) fn member_completions(
        &self,
        mod_idx: usize,
        recv: &str,
        offset: usize,
    ) -> Vec<Value> {
        let mut items = Vec::new();
        let mut seen = HashSet::new();

        if let Some(target_mod) = self.resolve_import_module(mod_idx, recv) {
            for d in &target_mod.decls {
                if (d.is_pub || target_mod.is_std) && seen.insert(d.name.clone()) {
                    items.push(decl_completion_item(d));
                }
            }
            return items;
        }
        if let Some((_, type_decl)) = self.resolve_named_decl(mod_idx, recv) {
            for ch in &type_decl.children {
                if seen.insert(ch.name.clone()) {
                    items.push(decl_completion_item(ch));
                }
            }
            return items;
        }

        let Some(module) = self.modules.get(mod_idx) else {
            return items;
        };
        if let Some(local) = find_local_at(module, recv, offset) {
            for &(name, sig) in builtin_methods_for_type(local.ty.as_deref()) {
                if seen.insert(name.to_string()) {
                    items.push(json!({
                        "label": name,
                        "kind": 2,
                        "detail": sig,
                    }));
                }
            }
            if let Some(ty_str) = &local.ty {
                let base_ty = base_type_name(ty_str);
                if let Some((_, type_decl)) = self.resolve_named_decl(mod_idx, base_ty) {
                    for ch in &type_decl.children {
                        if seen.insert(ch.name.clone()) {
                            items.push(decl_completion_item(ch));
                        }
                    }
                }
                for m in &self.modules {
                    for (t, d) in &m.extend_methods {
                        if base_type_name(t) == base_ty && seen.insert(d.name.clone()) {
                            items.push(decl_completion_item(d));
                        }
                    }
                }
            }
        }
        items
    }
}

pub(super) fn collect_typed_fn_locals(typed: &TypedProgram, out: &mut InferredLocalsByMod) {
    for func in &typed.funcs {
        let Some(file) = &func.source_file else {
            continue;
        };
        let norm_file = if file.starts_with("std/") {
            file.clone()
        } else {
            normalize_path(Path::new(file)).display().to_string()
        };
        let entry = out
            .entry(norm_file)
            .or_default()
            .entry((func.symbol.clone(), func.span.line))
            .or_default();
        for v in &func.locals {
            entry
                .entry(v.name.clone())
                .or_insert_with(|| format_hir_type(&typed.types, v.ty));
        }
    }
}

pub(super) fn resolve_module_location(
    file_path: &str,
    workspace_roots: &[PathBuf],
) -> (String, Option<PathBuf>) {
    if let Some(std_rel) = file_path.strip_prefix("std/") {
        for root in workspace_roots {
            let candidate = root.join("crates").join("tril").join("std").join(std_rel);
            if candidate.is_file() {
                let norm = normalize_path(&candidate);
                return (path_to_uri(&norm), Some(norm));
            }
        }
        return (format!("tril-std:///std/{std_rel}"), None);
    }
    let norm = normalize_path(Path::new(file_path));
    (path_to_uri(&norm), Some(norm))
}

#[inline]
fn pos_le(a: LspPosition, b: LspPosition) -> bool {
    a.line < b.line || (a.line == b.line && a.character <= b.character)
}

#[inline]
fn min_pos(a: LspPosition, b: LspPosition) -> LspPosition {
    if pos_le(a, b) { a } else { b }
}

#[inline]
fn max_pos(a: LspPosition, b: LspPosition) -> LspPosition {
    if pos_le(a, b) { b } else { a }
}

fn normalize_range(r: LspRange) -> LspRange {
    if pos_le(r.start, r.end) {
        r
    } else {
        LspRange {
            start: r.start,
            end: r.start,
        }
    }
}

pub(super) fn decl_to_document_symbol(module: &IndexedModule, d: &DeclSymbol) -> Value {
    let mut range = normalize_range(module.line_index.span_to_range(&module.source, d.full_span));
    let mut sel = module.line_index.span_to_range(&module.source, d.name_span);
    if !pos_le(sel.start, sel.end) {
        sel = range;
    }
    range.start = min_pos(range.start, sel.start);
    range.end = max_pos(range.end, sel.end);

    let children: Vec<Value> = d
        .children
        .iter()
        .map(|ch| decl_to_document_symbol(module, ch))
        .collect();
    let mut obj = json!({
        "name": d.name,
        "detail": d.detail,
        "kind": d.kind as u32,
        "range": range,
        "selectionRange": sel,
    });
    if !children.is_empty() {
        obj["children"] = Value::Array(children);
    }
    obj
}

pub(super) fn push_workspace_symbol(
    module: &IndexedModule,
    d: &DeclSymbol,
    q: &str,
    out: &mut Vec<Value>,
) {
    if !q.is_empty() && !d.name.to_ascii_lowercase().contains(q) {
        return;
    }
    let mut item = json!({
        "name": d.name,
        "kind": d.kind as u32,
        "location": location_for(module, d.name_span),
    });
    if let Some(container) = &d.container {
        item["containerName"] = Value::String(container.clone());
    }
    out.push(item);
}

pub(super) fn decl_completion_item(d: &DeclSymbol) -> Value {
    let kind = match d.kind {
        SymbolKindTag::Function => 3,
        SymbolKindTag::Method => 2,
        SymbolKindTag::Struct => 22,
        SymbolKindTag::Enum => 13,
        SymbolKindTag::EnumMember => 20,
        SymbolKindTag::Interface => 8,
        SymbolKindTag::Field => 5,
        SymbolKindTag::Constant => 21,
        SymbolKindTag::TypeParameter => 25,
        SymbolKindTag::Variable => 6,
    };
    let mut obj = json!({
        "label": d.name,
        "kind": kind,
        "detail": d.detail,
    });
    if let Some(doc) = &d.doc {
        obj["documentation"] = Value::String(doc.clone());
    }
    obj
}

pub(super) fn location_for(module: &IndexedModule, span: Span) -> Value {
    json!({
        "uri": module.uri,
        "range": module.line_index.span_to_range(&module.source, span),
    })
}

pub(super) fn markdown_hover(sig: &str, doc: Option<&str>, range: LspRange) -> Value {
    let mut body = format!("```tril\n{sig}\n```");
    if let Some(d) = doc
        && !d.trim().is_empty()
    {
        body.push_str("\n\n---\n\n");
        body.push_str(d);
    }
    json!({
        "contents": {
            "kind": "markdown",
            "value": body,
        },
        "range": range,
    })
}

pub(super) fn find_local_at<'a>(
    module: &'a IndexedModule,
    name: &str,
    offset: usize,
) -> Option<&'a LocalSymbol> {
    module
        .locals
        .iter()
        .filter(|l| l.name == name && span_contains(l.scope_span, offset))
        .min_by_key(|l| l.scope_span.end.saturating_sub(l.scope_span.start))
}

pub(super) fn span_contains(span: Span, offset: usize) -> bool {
    offset >= span.start && offset <= span.end
}

pub(super) fn span_contains_span(outer: Span, inner: Span) -> bool {
    inner.start >= outer.start && inner.end <= outer.end
}

pub(super) fn token_at_offset(tokens: &[Token], offset: usize) -> Option<usize> {
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.span.start <= offset && offset <= tok.span.end {
            return Some(idx);
        }
    }
    None
}

pub(super) fn receiver_ident_before(tokens: &[Token], tok_idx: usize) -> Option<String> {
    if tok_idx < 2 || !matches!(tokens[tok_idx - 1].kind, TokenKind::Dot) {
        return None;
    }
    match &tokens[tok_idx - 2].kind {
        TokenKind::Ident(s) => Some(s.clone()),
        _ => None,
    }
}

fn base_type_name(ty_str: &str) -> &str {
    let trimmed = ty_str.trim().strip_prefix("var ").unwrap_or(ty_str.trim());
    let no_q = trimmed.strip_suffix('?').unwrap_or(trimmed);
    no_q.split('<').next().unwrap_or(no_q).trim()
}

pub(super) fn line_prefix(source: &str, offset: usize) -> &str {
    let clamped = offset.min(source.len());
    let start = source[..clamped].rfind('\n').map_or(0, |i| i + 1);
    &source[start..clamped]
}

pub(super) fn member_receiver_prefix(line_prefix: &str) -> Option<String> {
    let before_ident =
        line_prefix.trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
    let before_dot = before_ident.strip_suffix('.')?;
    let rev: String = before_dot
        .chars()
        .rev()
        .take_while(|&c| c.is_ascii_alphanumeric() || c == '_')
        .collect();
    if rev.is_empty() {
        None
    } else {
        Some(rev.chars().rev().collect())
    }
}

fn scan_call_context(source: &str, offset: usize) -> Option<(String, usize)> {
    let bytes = source.as_bytes();
    let mut i = offset.min(bytes.len());
    let mut depth = 0i32;
    let mut commas = 0usize;

    while i > 0 {
        i -= 1;
        match bytes[i] {
            b')' => depth += 1,
            b'(' => {
                if depth == 0 {
                    let prefix = source[..i].trim_end();
                    let start = prefix
                        .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.')
                        .map_or(0, |k| k + 1);
                    let callee = prefix[start..].trim();
                    if callee.is_empty() {
                        return None;
                    }
                    return Some((callee.to_string(), commas));
                }
                depth -= 1;
            }
            b',' if depth == 0 => commas += 1,
            b'\n' if depth == 0 => {}
            b';' | b'{' if depth == 0 => return None,
            _ => {}
        }
    }
    None
}

pub(super) const fn kw_str(kw: Kw) -> &'static str {
    match kw {
        Kw::Val => "val",
        Kw::Var => "var",
        Kw::Func => "func",
        Kw::Struct => "struct",
        Kw::Enum => "enum",
        Kw::Interface => "interface",
        Kw::Extend => "extend",
        Kw::Match => "match",
        Kw::If => "if",
        Kw::Else => "else",
        Kw::While => "while",
        Kw::For => "for",
        Kw::In => "in",
        Kw::Loop => "loop",
        Kw::Break => "break",
        Kw::Continue => "continue",
        Kw::Return => "return",
        Kw::Use => "use",
        Kw::Pub => "pub",
        Kw::Const => "const",
        Kw::Move => "move",
        Kw::Unsafe => "unsafe",
        Kw::Asm => "asm",
        Kw::True => "true",
        Kw::False => "false",
        Kw::Null => "null",
        Kw::Add => "add",
        Kw::Sub => "sub",
        Kw::Mul => "mul",
        Kw::Div => "div",
        Kw::Mod => "mod",
        Kw::And => "and",
        Kw::Or => "or",
        Kw::Not => "not",
        Kw::Xor => "xor",
        Kw::Is => "is",
        Kw::IsNot => "is_not",
        Kw::As => "as",
        Kw::To => "to",
    }
}
