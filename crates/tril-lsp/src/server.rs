//! Stateful JSON-RPC 2.0 request/notification dispatcher for `tril-lsp`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::index::{ProjectIndex, SEMANTIC_TOKEN_TYPES};
use crate::transport::{read_message, write_message};
use crate::uri::{LineIndex, LspPosition, normalize_path, uri_to_path};
use crate::workspace::{AnalysisSnapshot, analyze_document};

pub struct LspServer {
    workspace_roots: Vec<PathBuf>,
    open_docs: HashMap<PathBuf, String>,
    published_diag_uris: HashSet<String>,
    cached: Option<(AnalysisSnapshot, ProjectIndex)>,
    shutdown_requested: bool,
}

impl Default for LspServer {
    fn default() -> Self {
        Self::new()
    }
}

impl LspServer {
    pub fn new() -> Self {
        Self {
            workspace_roots: Vec::new(),
            open_docs: HashMap::new(),
            published_diag_uris: HashSet::new(),
            cached: None,
            shutdown_requested: false,
        }
    }

    pub fn serve<R: BufRead, W: Write>(
        &mut self,
        reader: &mut R,
        writer: &mut W,
    ) -> io::Result<()> {
        while let Some(msg) = read_message(reader)? {
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").cloned();
            let params = msg.get("params").cloned().unwrap_or(Value::Null);

            match (id, method) {
                (Some(req_id), Some(m)) => {
                    let resp = self.handle_request(req_id, m, &params, writer)?;
                    write_message(writer, &resp)?;
                }
                (None, Some(m)) => {
                    let should_exit = self.handle_notification(m, &params, writer)?;
                    if should_exit {
                        break;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn handle_request<W: Write>(
        &mut self,
        id: Value,
        method: &str,
        params: &Value,
        _writer: &mut W,
    ) -> io::Result<Value> {
        let result = match method {
            "initialize" => {
                self.capture_workspace_roots(params);
                Ok(json!({
                    "capabilities": {
                        "textDocumentSync": {
                            "openClose": true,
                            "change": 1,
                            "save": { "includeText": true }
                        },
                        "hoverProvider": true,
                        "definitionProvider": true,
                        "referencesProvider": true,
                        "documentSymbolProvider": true,
                        "workspaceSymbolProvider": true,
                        "documentFormattingProvider": true,
                        "completionProvider": {
                            "triggerCharacters": [".", ":"]
                        },
                        "signatureHelpProvider": {
                            "triggerCharacters": ["(", ","]
                        },
                        "semanticTokensProvider": {
                            "legend": {
                                "tokenTypes": SEMANTIC_TOKEN_TYPES,
                                "tokenModifiers": []
                            },
                            "full": true
                        }
                    },
                    "serverInfo": {
                        "name": "tril-lsp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }))
            }
            "shutdown" => {
                self.shutdown_requested = true;
                Ok(Value::Null)
            }
            "textDocument/hover" => {
                let res = self
                    .text_doc_pos(params)
                    .and_then(|(path, pos)| self.ensure_index(&path).hover(&path, pos))
                    .unwrap_or(Value::Null);
                Ok(res)
            }
            "textDocument/definition" => {
                let res = self
                    .text_doc_pos(params)
                    .and_then(|(path, pos)| self.ensure_index(&path).goto_definition(&path, pos))
                    .unwrap_or(Value::Null);
                Ok(res)
            }
            "textDocument/references" => {
                let include_decl = params
                    .get("context")
                    .and_then(|c| c.get("includeDeclaration"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let items = self
                    .text_doc_pos(params)
                    .map(|(path, pos)| {
                        self.ensure_index(&path)
                            .find_references(&path, pos, include_decl)
                    })
                    .unwrap_or_default();
                Ok(Value::Array(items))
            }
            "textDocument/documentSymbol" => {
                let items = self
                    .text_doc_path(params)
                    .map(|path| self.ensure_index(&path).document_symbols(&path))
                    .unwrap_or_default();
                Ok(Value::Array(items))
            }
            "workspace/symbol" => {
                let query = params.get("query").and_then(Value::as_str).unwrap_or("");
                let items = if let Some((_, idx)) = &self.cached {
                    idx.workspace_symbols(query)
                } else if let Some(any_open) = self.open_docs.keys().next().cloned() {
                    self.ensure_index(&any_open).workspace_symbols(query)
                } else {
                    Vec::new()
                };
                Ok(Value::Array(items))
            }
            "textDocument/completion" => {
                let items = self
                    .text_doc_pos(params)
                    .map(|(path, pos)| self.ensure_index(&path).completions(&path, pos))
                    .unwrap_or_default();
                Ok(Value::Array(items))
            }
            "textDocument/signatureHelp" => {
                let res = self
                    .text_doc_pos(params)
                    .and_then(|(path, pos)| self.ensure_index(&path).signature_help(&path, pos))
                    .unwrap_or(Value::Null);
                Ok(res)
            }
            "textDocument/semanticTokens/full" => {
                let data = self
                    .text_doc_path(params)
                    .map(|path| self.ensure_index(&path).semantic_tokens(&path))
                    .unwrap_or_default();
                Ok(json!({ "data": data }))
            }
            "textDocument/formatting" => {
                let edits = self.format_document(params);
                Ok(Value::Array(edits))
            }
            _ => Err((-32601, format!("method not supported: {method}"))),
        };

        Ok(match result {
            Ok(val) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": val,
            }),
            Err((code, message)) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": code,
                    "message": message,
                }
            }),
        })
    }

    fn handle_notification<W: Write>(
        &mut self,
        method: &str,
        params: &Value,
        writer: &mut W,
    ) -> io::Result<bool> {
        match method {
            "exit" => return Ok(true),
            "textDocument/didOpen" => {
                if let Some(doc) = params.get("textDocument")
                    && let (Some(uri), Some(text)) = (
                        doc.get("uri").and_then(Value::as_str),
                        doc.get("text").and_then(Value::as_str),
                    )
                    && let Some(path) = uri_to_path(uri)
                {
                    let norm = normalize_path(&path);
                    self.open_docs.insert(norm.clone(), text.to_string());
                    self.reanalyze_and_publish(&norm, writer)?;
                }
            }
            "textDocument/didChange" => {
                if let (Some(uri), Some(changes)) = (
                    params
                        .get("textDocument")
                        .and_then(|d| d.get("uri"))
                        .and_then(Value::as_str),
                    params.get("contentChanges").and_then(Value::as_array),
                ) && let Some(last) = changes.last()
                    && let Some(text) = last.get("text").and_then(Value::as_str)
                    && let Some(path) = uri_to_path(uri)
                {
                    let norm = normalize_path(&path);
                    self.open_docs.insert(norm.clone(), text.to_string());
                    self.reanalyze_and_publish(&norm, writer)?;
                }
            }
            "textDocument/didSave" => {
                if let Some(uri) = params
                    .get("textDocument")
                    .and_then(|d| d.get("uri"))
                    .and_then(Value::as_str)
                    && let Some(path) = uri_to_path(uri)
                {
                    let norm = normalize_path(&path);
                    if let Some(text) = params.get("text").and_then(Value::as_str) {
                        self.open_docs.insert(norm.clone(), text.to_string());
                    }
                    self.reanalyze_and_publish(&norm, writer)?;
                }
            }
            "textDocument/didClose" => {
                if let Some(uri) = params
                    .get("textDocument")
                    .and_then(|d| d.get("uri"))
                    .and_then(Value::as_str)
                {
                    if let Some(path) = uri_to_path(uri) {
                        self.open_docs.remove(&normalize_path(&path));
                    }
                    if self.published_diag_uris.remove(uri) {
                        Self::publish_diags(writer, uri, &[])?;
                    }
                    self.cached = None;
                }
            }
            "workspace/didChangeWatchedFiles" => {
                if let Some((snap, _)) = &self.cached {
                    let active = snap.active_path.clone();
                    self.reanalyze_and_publish(&active, writer)?;
                } else if let Some(first) = self.open_docs.keys().next().cloned() {
                    self.reanalyze_and_publish(&first, writer)?;
                }
            }
            _ => {}
        }
        Ok(false)
    }

    fn capture_workspace_roots(&mut self, params: &Value) {
        self.workspace_roots.clear();
        if let Some(folders) = params.get("workspaceFolders").and_then(Value::as_array) {
            for f in folders {
                if let Some(uri) = f.get("uri").and_then(Value::as_str)
                    && let Some(p) = uri_to_path(uri)
                {
                    self.workspace_roots.push(normalize_path(&p));
                }
            }
        }
        if self.workspace_roots.is_empty()
            && let Some(uri) = params.get("rootUri").and_then(Value::as_str)
            && let Some(p) = uri_to_path(uri)
        {
            self.workspace_roots.push(normalize_path(&p));
        }
    }

    fn text_doc_path(&self, params: &Value) -> Option<PathBuf> {
        let uri = params
            .get("textDocument")
            .and_then(|d| d.get("uri"))
            .and_then(Value::as_str)?;
        uri_to_path(uri).map(|p| normalize_path(&p))
    }

    fn text_doc_pos(&self, params: &Value) -> Option<(PathBuf, LspPosition)> {
        let path = self.text_doc_path(params)?;
        let pos = params.get("position")?;
        let line = pos.get("line").and_then(Value::as_u64)? as u32;
        let character = pos.get("character").and_then(Value::as_u64)? as u32;
        Some((path, LspPosition { line, character }))
    }

    fn ensure_index(&mut self, path: &Path) -> &ProjectIndex {
        let norm = normalize_path(path);
        let stale = match &self.cached {
            Some((snap, _)) => snap.active_path != norm,
            None => true,
        };
        if stale {
            let docs = Arc::new(self.open_docs.clone());
            let snap = analyze_document(&norm, &docs, &self.workspace_roots);
            let idx = ProjectIndex::build(&snap);
            self.cached = Some((snap, idx));
        }
        &self.cached.as_ref().unwrap().1
    }

    fn reanalyze_and_publish<W: Write>(&mut self, path: &Path, writer: &mut W) -> io::Result<()> {
        let docs = Arc::new(self.open_docs.clone());
        let snap = analyze_document(path, &docs, &self.workspace_roots);
        let idx = ProjectIndex::build(&snap);

        let mut next_published = HashSet::new();
        for (uri, diags) in &snap.diagnostics {
            let vals: Vec<Value> = diags
                .iter()
                .map(|d| serde_json::to_value(d).unwrap_or(Value::Null))
                .collect();
            Self::publish_diags(writer, uri, &vals)?;
            if !vals.is_empty() {
                next_published.insert(uri.clone());
            }
        }
        // Clear any URI that previously had diagnostics and now has 0.
        for stale_uri in self.published_diag_uris.difference(&next_published) {
            Self::publish_diags(writer, stale_uri, &[])?;
        }
        self.published_diag_uris = next_published;
        self.cached = Some((snap, idx));
        Ok(())
    }

    fn format_document(&self, params: &Value) -> Vec<Value> {
        let Some(path) = self.text_doc_path(params) else {
            return Vec::new();
        };
        let Some(src) = self
            .open_docs
            .get(&path)
            .cloned()
            .or_else(|| fs::read_to_string(&path).ok())
        else {
            return Vec::new();
        };
        let Ok(formatted) = tril::fmt::format_source(&src) else {
            return Vec::new();
        };
        if formatted == src {
            return Vec::new();
        }
        let end_pos = LineIndex::new(&src).offset_to_position(&src, src.len());
        vec![json!({
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": end_pos
            },
            "newText": formatted
        })]
    }

    fn publish_diags<W: Write>(writer: &mut W, uri: &str, diags: &[Value]) -> io::Result<()> {
        write_message(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": uri,
                    "diagnostics": diags,
                }
            }),
        )
    }
}
