//! Live editor buffer overlays, `trit.toml` workspace discovery, and diagnostic translation.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use tril::ast::Program;
use tril::diag::CompileError;
use tril::hir::TypedProgram;
use tril::module::{FsModuleSource, LoadedGraph, ModuleSource};
use tril::{CompileKind, PackageGraph};
use trit::manifest::{
    TargetKind, build_package_graph_for_entry, discover_manifest, find_lib_entry,
    load_project_context,
};

use crate::uri::{LineIndex, LspRange, normalize_path, path_to_uri};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LspDiagRelated {
    pub location: LspLocation,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct LspLocation {
    pub uri: String,
    pub range: LspRange,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LspDiagnostic {
    pub range: LspRange,
    pub severity: u32,
    pub source: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_information: Vec<LspDiagRelated>,
}

/// In-memory editor overlay wrapped over a filesystem `ModuleSource`.
pub struct OverlayModuleSource {
    inner: Box<dyn ModuleSource>,
    open_docs: Arc<HashMap<PathBuf, String>>,
}

impl OverlayModuleSource {
    pub fn new(inner: Box<dyn ModuleSource>, open_docs: Arc<HashMap<PathBuf, String>>) -> Self {
        Self { inner, open_docs }
    }

    fn overlay_for(&self, path: &[String]) -> Option<&str> {
        let disk_path = PathBuf::from(self.inner.display_path(path));
        let key = normalize_path(&disk_path);
        self.open_docs.get(&key).map(String::as_str)
    }
}

impl ModuleSource for OverlayModuleSource {
    fn has_module(&self, path: &[String]) -> bool {
        self.overlay_for(path).is_some() || self.inner.has_module(path)
    }

    fn read_module(&self, path: &[String]) -> Result<String, String> {
        if let Some(src) = self.overlay_for(path) {
            return Ok(src.to_string());
        }
        self.inner.read_module(path)
    }

    fn display_path(&self, path: &[String]) -> String {
        self.inner.display_path(path)
    }

    fn is_tlib_stub(&self) -> bool {
        self.inner.is_tlib_stub()
    }

    fn dyna_dep_ref(&self) -> Option<tril::ast::DynaDepRef> {
        self.inner.dyna_dep_ref()
    }
}

/// Complete semantic + AST snapshot produced for the active workspace / file.
pub struct AnalysisSnapshot {
    pub active_path: PathBuf,
    pub active_source: String,
    pub active_program: Option<Program>,
    pub loaded_graph: Option<LoadedGraph>,
    pub fallback_modules: Vec<tril::module::LoadedModule>,
    pub typed_program: Option<TypedProgram>,
    pub diagnostics: HashMap<String, Vec<LspDiagnostic>>,
    pub workspace_roots: Vec<PathBuf>,
}

fn read_with_overlay(path: &Path, open_docs: &HashMap<PathBuf, String>) -> Result<String, String> {
    let norm = normalize_path(path);
    if let Some(src) = open_docs.get(&norm) {
        return Ok(src.clone());
    }
    fs::read_to_string(path).map_err(|e| format!("failed to read '{}': {e}", path.display()))
}

fn apply_overlay_to_graph(graph: &mut PackageGraph, open_docs: &Arc<HashMap<PathBuf, String>>) {
    for pkg in &mut graph.packages {
        if pkg.source.is_tlib_stub() {
            continue;
        }
        let dummy: Box<dyn ModuleSource> = Box::new(tril::module::EmptyModuleSource);
        let inner = std::mem::replace(&mut pkg.source, dummy);
        pkg.source = Box::new(OverlayModuleSource::new(inner, Arc::clone(open_docs)));
    }
}

struct EntryTarget {
    entry_path: PathBuf,
    entry_dir: PathBuf,
    kind: CompileKind,
    package_graph: Option<PackageGraph>,
    manifest_error: Option<String>,
}

fn resolve_entry_target(
    active_path: &Path,
    active_ast: Option<&Program>,
    open_docs: &Arc<HashMap<PathBuf, String>>,
) -> EntryTarget {
    let norm_active = normalize_path(active_path);
    let parent_dir = active_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    let fallback_kind = if active_ast.is_some_and(has_main_func) {
        CompileKind::Bin
    } else {
        CompileKind::Lib
    };

    if let Ok(manifest_path) = discover_manifest(None, &parent_dir) {
        match load_project_context(&manifest_path) {
            Ok(ctx) => {
                let pkg = ctx
                    .packages
                    .iter()
                    .find(|p| norm_active.starts_with(normalize_path(&p.dir)))
                    .or_else(|| ctx.packages.first());
                if let Some(pkg) = pkg {
                    let examples_dir = normalize_path(&pkg.dir.join("examples"));
                    let src_dir = pkg.dir.join("src");
                    let main_tril = src_dir.join("main.tril");
                    let main_exists =
                        main_tril.is_file() || open_docs.contains_key(&normalize_path(&main_tril));

                    let (entry_path, entry_dir, mount_self_lib, kind) =
                        if norm_active.starts_with(&examples_dir) {
                            (
                                active_path.to_path_buf(),
                                pkg.dir.join("examples"),
                                true,
                                CompileKind::Bin,
                            )
                        } else if pkg.kinds.contains(&TargetKind::Bin) && main_exists {
                            (main_tril, src_dir, true, CompileKind::Bin)
                        } else if let Some((lib_root, lib_entry)) = find_lib_entry(&pkg.dir) {
                            let kind = if pkg.kinds.contains(&TargetKind::Lib) {
                                CompileKind::Lib
                            } else {
                                CompileKind::Dyna
                            };
                            (lib_entry, lib_root, false, kind)
                        } else {
                            (
                                active_path.to_path_buf(),
                                parent_dir.clone(),
                                false,
                                fallback_kind,
                            )
                        };

                    match build_package_graph_for_entry(
                        &pkg.clone(),
                        entry_dir.clone(),
                        mount_self_lib,
                        false,
                    ) {
                        Ok(mut graph) => {
                            apply_overlay_to_graph(&mut graph, open_docs);
                            return EntryTarget {
                                entry_path,
                                entry_dir,
                                kind,
                                package_graph: Some(graph),
                                manifest_error: None,
                            };
                        }
                        Err(err) => {
                            return EntryTarget {
                                entry_path: active_path.to_path_buf(),
                                entry_dir: parent_dir,
                                kind: fallback_kind,
                                package_graph: None,
                                manifest_error: Some(err),
                            };
                        }
                    }
                }
            }
            Err(err) => {
                return EntryTarget {
                    entry_path: active_path.to_path_buf(),
                    entry_dir: parent_dir,
                    kind: fallback_kind,
                    package_graph: None,
                    manifest_error: Some(err),
                };
            }
        }
    }

    EntryTarget {
        entry_path: active_path.to_path_buf(),
        entry_dir: parent_dir,
        kind: fallback_kind,
        package_graph: None,
        manifest_error: None,
    }
}

fn has_main_func(program: &Program) -> bool {
    program
        .items
        .iter()
        .any(|item| matches!(item, tril::ast::TopItem::Func(f) if f.name == "main"))
}

fn parse_single_buffer(src: &str) -> Result<Program, CompileError> {
    let tokens = tril::lexer::tokenize(src)?;
    tril::parser::parse(tokens)
}

fn push_compile_error_diagnostics(
    err: &CompileError,
    fallback_path: &Path,
    open_docs: &HashMap<PathBuf, String>,
    source_cache: &mut HashMap<PathBuf, String>,
    out: &mut HashMap<String, Vec<LspDiagnostic>>,
) {
    let file_path = err
        .file()
        .map(PathBuf::from)
        .unwrap_or_else(|| fallback_path.to_path_buf());
    let norm_file = normalize_path(&file_path);
    let uri = path_to_uri(&norm_file);

    let source_text = if let Some(s) = err.source() {
        s.to_string()
    } else if let Some(cached) = source_cache.get(&norm_file) {
        cached.clone()
    } else {
        let loaded = read_with_overlay(&norm_file, open_docs).unwrap_or_default();
        source_cache.insert(norm_file.clone(), loaded.clone());
        loaded
    };

    let line_index = LineIndex::new(&source_text);
    let range = line_index.span_to_range(&source_text, err.span);

    let mut message = err.message.clone();
    let mut related_information = Vec::new();
    for note in err.notes() {
        if let Some(note_span) = note.span {
            let note_path = note
                .file
                .as_deref()
                .map(PathBuf::from)
                .map(|p| normalize_path(&p))
                .unwrap_or_else(|| norm_file.clone());
            let note_src = note
                .source
                .as_deref()
                .map(str::to_string)
                .or_else(|| read_with_overlay(&note_path, open_docs).ok())
                .unwrap_or_default();
            let note_idx = LineIndex::new(&note_src);
            related_information.push(LspDiagRelated {
                location: LspLocation {
                    uri: path_to_uri(&note_path),
                    range: note_idx.span_to_range(&note_src, note_span),
                },
                message: note.message.clone(),
            });
        } else {
            message.push_str("\nnote: ");
            message.push_str(&note.message);
        }
    }

    out.entry(uri).or_default().push(LspDiagnostic {
        range,
        severity: 1,
        source: "tril",
        message,
        related_information,
    });

    for related in err.related_errors() {
        push_compile_error_diagnostics(related, fallback_path, open_docs, source_cache, out);
    }
}

/// Analyzes the active `.tril` document within its `trit.toml` workspace (if present) and
/// returns diagnostics plus typed/AST snapshots for LSP queries.
pub fn analyze_document(
    active_path: &Path,
    open_docs: &Arc<HashMap<PathBuf, String>>,
    workspace_roots: &[PathBuf],
) -> AnalysisSnapshot {
    let norm_active = normalize_path(active_path);
    let active_source = read_with_overlay(&norm_active, open_docs).unwrap_or_default();
    let mut diagnostics: HashMap<String, Vec<LspDiagnostic>> = HashMap::new();
    let mut source_cache: HashMap<PathBuf, String> = HashMap::new();
    source_cache.insert(norm_active.clone(), active_source.clone());

    let active_program = match parse_single_buffer(&active_source) {
        Ok(prog) => Some(prog),
        Err(err) => {
            push_compile_error_diagnostics(
                &err,
                &norm_active,
                open_docs,
                &mut source_cache,
                &mut diagnostics,
            );
            None
        }
    };

    let target = resolve_entry_target(&norm_active, active_program.as_ref(), open_docs);
    if let Some(ref manifest_err) = target.manifest_error {
        diagnostics
            .entry(path_to_uri(&norm_active))
            .or_default()
            .push(LspDiagnostic {
                range: LspRange::default(),
                severity: 2,
                source: "trit",
                message: manifest_err.clone(),
                related_information: Vec::new(),
            });
    }

    let entry_norm = normalize_path(&target.entry_path);
    let entry_src =
        read_with_overlay(&entry_norm, open_docs).unwrap_or_else(|_| active_source.clone());
    let stem = entry_norm
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string);
    let entry_file_str = entry_norm.display().to_string();

    let graph_res = if let Some(pkg_graph) = &target.package_graph {
        tril::module::load_program_with_packages(
            &entry_src,
            stem.as_deref(),
            &entry_file_str,
            pkg_graph,
        )
    } else {
        let overlay = OverlayModuleSource::new(
            Box::new(FsModuleSource {
                root_dir: target.entry_dir.clone(),
            }),
            Arc::clone(open_docs),
        );
        tril::module::load_program_with_file(&entry_src, stem.as_deref(), &entry_file_str, &overlay)
    };

    let (loaded_graph, typed_program) = match graph_res {
        Ok(graph) => {
            let active_in_graph = graph
                .modules
                .iter()
                .any(|m| normalize_path(Path::new(&m.file_path)) == norm_active);
            let checked = tril::check::check_loaded_graph_with_kind(&graph, target.kind);
            let typed = match checked {
                Ok(t) => Some(t),
                Err(err) => {
                    push_compile_error_diagnostics(
                        &err,
                        &entry_norm,
                        open_docs,
                        &mut source_cache,
                        &mut diagnostics,
                    );
                    None
                }
            };
            // If the user is editing an orphan/unimported submodule, still type-check it standalone.
            if !active_in_graph && entry_norm != norm_active && active_program.is_some() {
                check_standalone_overlay(
                    &norm_active,
                    &active_source,
                    &target.entry_dir,
                    open_docs,
                    &mut source_cache,
                    &mut diagnostics,
                );
            }
            (Some(graph), typed)
        }
        Err(err) => {
            push_compile_error_diagnostics(
                &err,
                &entry_norm,
                open_docs,
                &mut source_cache,
                &mut diagnostics,
            );
            if entry_norm != norm_active && active_program.is_some() {
                check_standalone_overlay(
                    &norm_active,
                    &active_source,
                    &target.entry_dir,
                    open_docs,
                    &mut source_cache,
                    &mut diagnostics,
                );
            }
            (None, None)
        }
    };

    let fallback_modules = if loaded_graph.is_none() {
        load_fallback_imports(&active_source, &target, open_docs)
    } else {
        Vec::new()
    };

    // Deduplicate identical diagnostics per URI when both direct parse and graph check hit the same error.
    for diags in diagnostics.values_mut() {
        let mut seen = HashSet::new();
        diags.retain(|d| {
            seen.insert((
                d.range.start.line,
                d.range.start.character,
                d.range.end.line,
                d.range.end.character,
                d.message.clone(),
            ))
        });
    }

    AnalysisSnapshot {
        active_path: norm_active,
        active_source,
        active_program,
        loaded_graph,
        fallback_modules,
        typed_program,
        diagnostics,
        workspace_roots: workspace_roots.to_vec(),
    }
}

fn load_fallback_imports(
    active_source: &str,
    target: &EntryTarget,
    open_docs: &Arc<HashMap<PathBuf, String>>,
) -> Vec<tril::module::LoadedModule> {
    let Ok(tokens) = tril::lexer::tokenize(active_source) else {
        return Vec::new();
    };
    let use_paths = extract_use_paths(&tokens);
    let mut out = Vec::new();
    let mut seen_files = HashSet::new();

    for path in use_paths {
        if path.len() >= 2 && path[0] == "std" {
            if let Some(src) = tril::module::builtin_std_source(&path) {
                let fp = format!("std/{}.tril", path[1]);
                if seen_files.insert(fp.clone())
                    && let Ok(graph) = tril::module::load_program_with_file(
                        src,
                        Some(&path[1]),
                        &fp,
                        &tril::module::EmptyModuleSource,
                    )
                {
                    for mut m in graph.modules {
                        if !m.path.starts_with(&["std".to_string()]) {
                            let mut full = vec!["std".to_string()];
                            full.extend(m.path);
                            m.path = full;
                        }
                        out.push(m);
                    }
                }
            }
            continue;
        }

        // Load sibling or workspace module via package graph / FsModuleSource overlay.
        let synthetic = format!("use {}\n", path.join("."));
        let dummy_path = target
            .entry_dir
            .join("__lsp_probe__.tril")
            .display()
            .to_string();
        let res = if let Some(pkg_graph) = &target.package_graph {
            tril::module::load_program_with_packages(
                &synthetic,
                Some("__lsp_probe__"),
                &dummy_path,
                pkg_graph,
            )
        } else {
            let overlay = OverlayModuleSource::new(
                Box::new(FsModuleSource {
                    root_dir: target.entry_dir.clone(),
                }),
                Arc::clone(open_docs),
            );
            tril::module::load_program_with_file(
                &synthetic,
                Some("__lsp_probe__"),
                &dummy_path,
                &overlay,
            )
        };
        if let Ok(graph) = res {
            for m in graph.modules {
                if m.file_path != dummy_path && seen_files.insert(m.file_path.clone()) {
                    out.push(m);
                }
            }
        }
    }
    out
}

fn extract_use_paths(tokens: &[tril::lexer::Token]) -> Vec<Vec<String>> {
    use tril::lexer::{Kw, TokenKind};
    let mut paths = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if matches!(tokens[i].kind, TokenKind::Kw(Kw::Use)) {
            i += 1;
            let mut segs = Vec::new();
            while i < tokens.len() {
                if let TokenKind::Ident(s) = &tokens[i].kind {
                    segs.push(s.clone());
                    i += 1;
                    if matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Dot)) {
                        i += 1;
                        continue;
                    }
                }
                break;
            }
            if !segs.is_empty() {
                paths.push(segs);
            }
        } else {
            i += 1;
        }
    }
    paths
}

fn check_standalone_overlay(
    active_path: &Path,
    active_source: &str,
    root_dir: &Path,
    open_docs: &Arc<HashMap<PathBuf, String>>,
    source_cache: &mut HashMap<PathBuf, String>,
    diagnostics: &mut HashMap<String, Vec<LspDiagnostic>>,
) {
    let overlay = OverlayModuleSource::new(
        Box::new(FsModuleSource {
            root_dir: root_dir.to_path_buf(),
        }),
        Arc::clone(open_docs),
    );
    let stem = active_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string);
    let file_str = active_path.display().to_string();
    match tril::module::load_program_with_file(active_source, stem.as_deref(), &file_str, &overlay)
    {
        Ok(graph) => {
            if let Err(err) = tril::check::check_loaded_graph_with_kind(&graph, CompileKind::Lib) {
                push_compile_error_diagnostics(
                    &err,
                    active_path,
                    open_docs,
                    source_cache,
                    diagnostics,
                );
            }
        }
        Err(err) => {
            push_compile_error_diagnostics(&err, active_path, open_docs, source_cache, diagnostics);
        }
    }
}
