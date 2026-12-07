//! Workspace semantic & AST symbol index powering hover, goto-definition, references,
//! completion, signature help, document/workspace symbols, and semantic tokens.

mod docs;
mod extra;
mod recover;
mod walk;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tril::lexer::{Token, TokenKind};

use crate::uri::{LineIndex, LspPosition, LspRange, normalize_path, path_to_uri};
use crate::workspace::AnalysisSnapshot;
use docs::{
    BUILTIN_KEYWORDS, BUILTIN_TYPES, STD_MODULES, builtin_keyword_doc, builtin_methods_for_type,
};
use extra::{
    collect_typed_fn_locals, decl_completion_item, decl_to_document_symbol, find_local_at, kw_str,
    line_prefix, location_for, markdown_hover, member_receiver_prefix, push_workspace_symbol,
    receiver_ident_before, resolve_module_location, span_contains, span_contains_span,
    token_at_offset,
};
use walk::{
    DeclSymbol, ImportEntry, ImportTarget, LocalSymbol, SymbolKindTag, extract_module_info,
    token_is_keyword,
};

pub(super) type ModFnLocals = HashMap<(String, usize), HashMap<String, String>>;
pub(super) type InferredLocalsByMod = HashMap<String, ModFnLocals>;

pub const SEMANTIC_TOKEN_TYPES: &[&str] = &[
    "namespace",
    "type",
    "enum",
    "interface",
    "struct",
    "typeParameter",
    "parameter",
    "variable",
    "property",
    "enumMember",
    "function",
    "method",
    "keyword",
    "string",
    "number",
    "operator",
];

#[derive(Clone, Debug)]
pub(super) struct IndexedModule {
    uri: String,
    mod_path: Vec<String>,
    display_name: String,
    is_std: bool,
    source: String,
    line_index: LineIndex,
    tokens: Vec<Token>,
    decls: Vec<DeclSymbol>,
    extend_methods: Vec<(String, DeclSymbol)>,
    locals: Vec<LocalSymbol>,
    imports: Vec<ImportEntry>,
}

/// Indexed semantic view built from a `workspace::AnalysisSnapshot`.
pub struct ProjectIndex {
    modules: Vec<IndexedModule>,
    by_norm_path: HashMap<PathBuf, usize>,
    by_mod_path: HashMap<Vec<String>, Vec<usize>>,
}

impl ProjectIndex {
    pub fn build(snapshot: &AnalysisSnapshot) -> Self {
        let mut inferred_by_mod: InferredLocalsByMod = HashMap::new();
        if let Some(typed) = &snapshot.typed_program {
            collect_typed_fn_locals(typed, &mut inferred_by_mod);
        }

        let mut modules = Vec::new();
        let mut by_norm_path = HashMap::new();
        let mut by_mod_path: HashMap<Vec<String>, Vec<usize>> = HashMap::new();

        let graph_mods = snapshot
            .loaded_graph
            .as_ref()
            .map(|g| g.modules.as_slice())
            .unwrap_or(snapshot.fallback_modules.as_slice());

        for m in graph_mods {
            let is_std = m.file_path.starts_with("std/");
            let (uri, norm_path) = resolve_module_location(&m.file_path, &snapshot.workspace_roots);
            let tokens = tril::lexer::tokenize(&m.source).unwrap_or_default();
            let fn_locals = inferred_by_mod
                .get(&m.file_path)
                .cloned()
                .unwrap_or_default();
            let info = extract_module_info(&m.program, &m.source, &tokens, &fn_locals);
            let mod_path = if is_std && !m.path.starts_with(&["std".to_string()]) {
                let mut p = vec!["std".to_string()];
                p.extend(m.path.clone());
                p
            } else {
                m.path.clone()
            };

            let idx = modules.len();
            if let Some(np) = &norm_path {
                by_norm_path.insert(np.clone(), idx);
            }
            by_mod_path.entry(mod_path.clone()).or_default().push(idx);
            modules.push(IndexedModule {
                uri,
                mod_path,
                display_name: m.display_name.clone(),
                is_std,
                source: m.source.clone(),
                line_index: LineIndex::new(&m.source),
                tokens,
                decls: info.decls,
                extend_methods: info.extend_methods,
                locals: info.locals,
                imports: info.imports,
            });
        }

        if !by_norm_path.contains_key(&snapshot.active_path) {
            let uri = path_to_uri(&snapshot.active_path);
            let tokens = tril::lexer::tokenize(&snapshot.active_source).unwrap_or_default();
            let empty_map = HashMap::new();
            let info = if let Some(prog) = &snapshot.active_program {
                extract_module_info(prog, &snapshot.active_source, &tokens, &empty_map)
            } else {
                recover::recover_from_tokens(&snapshot.active_source, &tokens)
            };
            let display_name = snapshot
                .active_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("main")
                .to_string();
            let idx = modules.len();
            by_norm_path.insert(snapshot.active_path.clone(), idx);
            by_mod_path
                .entry(vec![display_name.clone()])
                .or_default()
                .push(idx);
            modules.push(IndexedModule {
                uri,
                mod_path: vec![display_name.clone()],
                display_name,
                is_std: false,
                source: snapshot.active_source.clone(),
                line_index: LineIndex::new(&snapshot.active_source),
                tokens,
                decls: info.decls,
                extend_methods: info.extend_methods,
                locals: info.locals,
                imports: info.imports,
            });
        }

        Self {
            modules,
            by_norm_path,
            by_mod_path,
        }
    }

    pub(super) fn module_for_path(&self, path: &Path) -> Option<(usize, &IndexedModule)> {
        let norm = normalize_path(path);
        self.by_norm_path
            .get(&norm)
            .and_then(|&idx| self.modules.get(idx).map(|m| (idx, m)))
    }

    pub fn document_symbols(&self, path: &Path) -> Vec<Value> {
        let Some((_, module)) = self.module_for_path(path) else {
            return Vec::new();
        };
        module
            .decls
            .iter()
            .map(|d| decl_to_document_symbol(module, d))
            .collect()
    }

    pub fn workspace_symbols(&self, query: &str) -> Vec<Value> {
        let q = query.trim().to_ascii_lowercase();
        let mut out = Vec::new();
        for module in &self.modules {
            if module.is_std && q.is_empty() {
                continue;
            }
            for d in &module.decls {
                push_workspace_symbol(module, d, &q, &mut out);
                for ch in &d.children {
                    push_workspace_symbol(module, ch, &q, &mut out);
                }
            }
        }
        out
    }

    pub fn hover(&self, path: &Path, pos: LspPosition) -> Option<Value> {
        let (mod_idx, module) = self.module_for_path(path)?;
        let offset = module.line_index.position_to_offset(&module.source, pos);

        let tok_idx = token_at_offset(&module.tokens, offset)?;
        let tok = &module.tokens[tok_idx];
        if let Some(kw) = token_is_keyword(tok)
            && let Some((sig, desc)) = builtin_keyword_doc(kw_str(kw))
        {
            return Some(markdown_hover(
                sig,
                Some(desc),
                module.line_index.span_to_range(&module.source, tok.span),
            ));
        }

        if let TokenKind::Ident(word) = &tok.kind {
            let range = module.line_index.span_to_range(&module.source, tok.span);

            if let Some(recv) = receiver_ident_before(&module.tokens, tok_idx) {
                if let Some((_, decl)) = self.resolve_member_symbol(mod_idx, &recv, word, offset) {
                    return Some(markdown_hover(&decl.detail, decl.doc.as_deref(), range));
                }
                if let Some(local) = find_local_at(module, &recv, offset)
                    && let Some((_, detail)) = builtin_methods_for_type(local.ty.as_deref())
                        .iter()
                        .find(|(m, _)| *m == word)
                {
                    return Some(markdown_hover(detail, None, range));
                }
            }

            if let Some(local) = find_local_at(module, word, offset) {
                let kw = if local.is_var { "var" } else { "val" };
                let kind = if local.is_param { "parameter" } else { "local" };
                let sig = match &local.ty {
                    Some(ty) => format!("{kw} {}: {ty}  ({kind})", local.name),
                    None => format!("{kw} {}  ({kind})", local.name),
                };
                return Some(markdown_hover(&sig, None, range));
            }

            if let Some(target_mod) = self.resolve_import_module(mod_idx, word) {
                let sig = format!("module {}", target_mod.display_name);
                let desc = STD_MODULES
                    .iter()
                    .find(|(n, _)| target_mod.display_name == format!("std.{n}"))
                    .map(|(_, d)| *d);
                return Some(markdown_hover(&sig, desc, range));
            }
            if let Some((_, decl)) = self.resolve_named_decl(mod_idx, word) {
                return Some(markdown_hover(&decl.detail, decl.doc.as_deref(), range));
            }
            if let Some((sig, desc)) = builtin_keyword_doc(word) {
                return Some(markdown_hover(sig, Some(desc), range));
            }
        }
        None
    }

    pub fn goto_definition(&self, path: &Path, pos: LspPosition) -> Option<Value> {
        let (mod_idx, module) = self.module_for_path(path)?;
        let offset = module.line_index.position_to_offset(&module.source, pos);
        let tok_idx = token_at_offset(&module.tokens, offset)?;
        let TokenKind::Ident(word) = &module.tokens[tok_idx].kind else {
            return None;
        };

        if let Some(imp) = module
            .imports
            .iter()
            .find(|imp| span_contains(imp.span, offset))
        {
            match &imp.target {
                ImportTarget::Module { path: p } | ImportTarget::Glob { path: p } => {
                    if let Some(target_mod) = self.find_module_by_path(p) {
                        return Some(json!({
                            "uri": target_mod.uri,
                            "range": LspRange::default(),
                        }));
                    }
                }
                ImportTarget::Symbol { path: p, item } => {
                    if word == item
                        && let Some(target_mod) = self.find_module_by_path(p)
                        && let Some(decl) = target_mod.decls.iter().find(|d| d.name == *item)
                    {
                        return Some(location_for(target_mod, decl.name_span));
                    }
                    if let Some(target_mod) = self.find_module_by_path(p) {
                        return Some(json!({
                            "uri": target_mod.uri,
                            "range": LspRange::default(),
                        }));
                    }
                }
            }
        }

        if let Some(recv) = receiver_ident_before(&module.tokens, tok_idx)
            && let Some((target_mod, decl)) =
                self.resolve_member_symbol(mod_idx, &recv, word, offset)
        {
            return Some(location_for(target_mod, decl.name_span));
        }

        if let Some(local) = find_local_at(module, word, offset) {
            return Some(location_for(module, local.name_span));
        }

        if let Some(target_mod) = self.resolve_import_module(mod_idx, word) {
            return Some(json!({
                "uri": target_mod.uri,
                "range": LspRange::default(),
            }));
        }

        if let Some((target_mod, decl)) = self.resolve_named_decl(mod_idx, word) {
            return Some(location_for(target_mod, decl.name_span));
        }

        None
    }

    pub fn find_references(
        &self,
        path: &Path,
        pos: LspPosition,
        include_declaration: bool,
    ) -> Vec<Value> {
        let Some((mod_idx, module)) = self.module_for_path(path) else {
            return Vec::new();
        };
        let offset = module.line_index.position_to_offset(&module.source, pos);
        let Some(tok_idx) = token_at_offset(&module.tokens, offset) else {
            return Vec::new();
        };
        let TokenKind::Ident(word) = &module.tokens[tok_idx].kind else {
            return Vec::new();
        };

        if let Some(local) = find_local_at(module, word, offset) {
            return module
                .tokens
                .iter()
                .filter_map(|t| {
                    let TokenKind::Ident(n) = &t.kind else {
                        return None;
                    };
                    if n != word || !span_contains_span(local.scope_span, t.span) {
                        return None;
                    }
                    if !include_declaration && t.span == local.name_span {
                        return None;
                    }
                    Some(location_for(module, t.span))
                })
                .collect();
        }

        let def_loc = self
            .resolve_named_decl(mod_idx, word)
            .map(|(m, d)| (&m.uri, d.name_span));
        let mut out = Vec::new();
        for m in &self.modules {
            if m.is_std && !def_loc.as_ref().is_some_and(|(u, _)| *u == &m.uri) {
                continue;
            }
            for t in &m.tokens {
                if let TokenKind::Ident(n) = &t.kind
                    && n == word
                {
                    if !include_declaration
                        && def_loc
                            .as_ref()
                            .is_some_and(|(u, sp)| *u == &m.uri && *sp == t.span)
                    {
                        continue;
                    }
                    out.push(location_for(m, t.span));
                }
            }
        }
        out
    }

    pub fn completions(&self, path: &Path, pos: LspPosition) -> Vec<Value> {
        let Some((mod_idx, module)) = self.module_for_path(path) else {
            return Vec::new();
        };
        let offset = module.line_index.position_to_offset(&module.source, pos);
        let prefix = line_prefix(&module.source, offset);
        let trimmed = prefix.trim_start();

        if let Some(rest) = trimmed.strip_prefix("use std.")
            && !rest.contains('{')
        {
            return STD_MODULES
                .iter()
                .map(|(name, doc)| {
                    json!({
                        "label": name,
                        "kind": 9,
                        "detail": format!("std.{name}"),
                        "documentation": doc,
                    })
                })
                .collect();
        }
        if trimmed == "use " || (trimmed.starts_with("use ") && !trimmed.contains('.')) {
            let mut items = vec![json!({
                "label": "std",
                "kind": 9,
                "detail": "Tril Standard Library",
            })];
            for m in &self.modules {
                if !m.is_std && m.uri != module.uri {
                    items.push(json!({
                        "label": m.mod_path.join("."),
                        "kind": 9,
                        "detail": m.display_name,
                    }));
                }
            }
            return items;
        }

        if let Some(recv) = member_receiver_prefix(prefix) {
            return self.member_completions(mod_idx, &recv, offset);
        }

        let mut items = Vec::new();
        let mut seen = HashSet::new();

        for local in &module.locals {
            if span_contains(local.scope_span, offset) && seen.insert(local.name.clone()) {
                items.push(json!({
                    "label": local.name,
                    "kind": 6,
                    "detail": local.ty.as_deref().unwrap_or("local"),
                }));
            }
        }
        for d in &module.decls {
            if seen.insert(d.name.clone()) {
                items.push(decl_completion_item(d));
            }
            if d.kind == SymbolKindTag::Enum {
                for v in &d.children {
                    if seen.insert(v.name.clone()) {
                        items.push(decl_completion_item(v));
                    }
                }
            }
        }
        for imp in &module.imports {
            match &imp.target {
                ImportTarget::Module { path: p } => {
                    if seen.insert(imp.local_name.clone()) {
                        items.push(json!({
                            "label": imp.local_name,
                            "kind": 9,
                            "detail": format!("module {}", p.join(".")),
                        }));
                    }
                }
                ImportTarget::Symbol { path: p, item } => {
                    if seen.insert(imp.local_name.clone()) {
                        if let Some(target_mod) = self.find_module_by_path(p)
                            && let Some(decl) = target_mod.decls.iter().find(|d| d.name == *item)
                        {
                            let mut obj = decl_completion_item(decl);
                            obj["label"] = Value::String(imp.local_name.clone());
                            items.push(obj);
                        } else {
                            items.push(json!({
                                "label": imp.local_name,
                                "kind": 12,
                                "detail": format!("{}.{item}", p.join(".")),
                            }));
                        }
                    }
                }
                ImportTarget::Glob { path: p } => {
                    if let Some(target_mod) = self.find_module_by_path(p) {
                        for d in &target_mod.decls {
                            if d.is_pub && seen.insert(d.name.clone()) {
                                items.push(decl_completion_item(d));
                            }
                        }
                    }
                }
            }
        }
        for bt in BUILTIN_TYPES {
            if seen.insert(bt.label.to_string()) {
                let mut obj = json!({
                    "label": bt.label,
                    "kind": bt.kind,
                    "detail": bt.detail,
                });
                if let Some(snippet) = bt.insert_text {
                    obj["insertText"] = Value::String(snippet.to_string());
                    obj["insertTextFormat"] = json!(2);
                }
                items.push(obj);
            }
        }
        for &kw in BUILTIN_KEYWORDS {
            if seen.insert(kw.to_string()) {
                items.push(json!({
                    "label": kw,
                    "kind": 14,
                    "detail": "keyword",
                }));
            }
        }
        items
    }
}
