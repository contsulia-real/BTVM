//! Multi-module / multi-file DAG loader, `use` resolution, and reserved `std.*` namespace.

use std::collections::HashMap;

use crate::ast::{Program, TopItem, UseDecl, UseGroupItem, UseKind};
use crate::diag::CompileError;
use crate::lexer;
use crate::parser;
use crate::span::Span;

mod sources;
pub use sources::{EmptyModuleSource, FsModuleSource, MemoryModuleSource};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ModuleId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PackageId(pub usize);

pub(crate) const STD_PKG: PackageId = PackageId(usize::MAX);

pub struct PackageSpec {
    pub id: PackageId,
    pub name: String,
    pub source: Box<dyn ModuleSource>,
    pub deps: HashMap<String, PackageId>,
    pub tlib_archive: Option<std::sync::Arc<tasm::tlib::TlibArchive>>,
}

pub struct PackageGraph {
    pub root: PackageId,
    pub packages: Vec<PackageSpec>,
    pub std_tlib: Option<std::sync::Arc<tasm::tlib::TlibArchive>>,
}

impl PackageGraph {
    pub fn with_std_tlib(mut self, archive: std::sync::Arc<tasm::tlib::TlibArchive>) -> Self {
        self.std_tlib = Some(archive);
        self
    }
}

#[derive(Clone, Debug)]
pub enum ResolvedUseKind {
    Module {
        full_path: Vec<String>,
        short_name: String,
        alias: Option<String>,
    },
    Symbol {
        name: String,
        alias: Option<String>,
    },
    Group(Vec<UseGroupItem>),
    Glob,
}

#[derive(Clone, Debug)]
pub struct ResolvedUse {
    pub is_pub: bool,
    pub target_mod: ModuleId,
    pub kind: ResolvedUseKind,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct LoadedModule {
    pub id: ModuleId,
    pub pkg_id: PackageId,
    pub path: Vec<String>,
    pub display_name: String,
    pub file_path: String,
    pub source: String,
    pub program: Program,
    pub imports: Vec<ResolvedUse>,
}

#[derive(Clone, Debug)]
pub struct LoadedGraph {
    pub modules: Vec<LoadedModule>,
    pub topo_order: Vec<ModuleId>,
    pub entry_id: ModuleId,
    pub tlib_archives: Vec<std::sync::Arc<tasm::tlib::TlibArchive>>,
}

pub trait ModuleSource {
    fn has_module(&self, path: &[String]) -> bool;
    fn read_module(&self, path: &[String]) -> Result<String, String>;
    fn display_path(&self, path: &[String]) -> String {
        format!("{}.tril", path.join("/"))
    }
    fn is_tlib_stub(&self) -> bool {
        false
    }
    fn dyna_dep_ref(&self) -> Option<crate::ast::DynaDepRef> {
        None
    }
}

fn stamp_dyna_dep(prog: &mut Program, dep_ref: &crate::ast::DynaDepRef) {
    let stamp = |link: &mut Option<crate::ast::ExternLink>| {
        if let Some(ext) = link
            && let Some(dep) = &mut ext.dyna_dep
            && dep.name.is_empty()
        {
            *dep = dep_ref.clone();
        }
    };
    for item in &mut prog.items {
        match item {
            TopItem::Func(f) => stamp(&mut f.extern_link),
            TopItem::Binding(b) => stamp(&mut b.extern_link),
            TopItem::Struct(s) => {
                for m in &mut s.methods {
                    stamp(&mut m.extern_link);
                }
            }
            TopItem::Extend(ext) => {
                for m in &mut ext.methods {
                    stamp(&mut m.extern_link);
                }
            }
            TopItem::Use(_) | TopItem::Enum(_) | TopItem::Interface(_) | TopItem::TypeAlias(_) => {}
        }
    }
}

/// All built-in modules under the reserved `std.*` namespace.
pub const STD_MODULES: &[&str] = &[
    "sys",
    "io",
    "fs",
    "env",
    "dyna",
    "parallel",
    "option",
    "cmp",
    "ops",
    "time",
    "rand",
    "math",
    "str",
    "collections",
    "algo",
    "test",
    "json",
    "net",
    "url",
    "http",
    "ws",
    "quic",
];

/// Built-in reserved `std.*` modules.
pub fn builtin_std_source(path: &[String]) -> Option<&'static str> {
    if path.len() == 2 && path[0] == "std" {
        match path[1].as_str() {
            "sys" => Some(include_str!("../std/sys.tril")),
            "io" => Some(include_str!("../std/io.tril")),
            "fs" => Some(include_str!("../std/fs.tril")),
            "env" => Some(include_str!("../std/env.tril")),
            "dyna" => Some(include_str!("../std/dyna.tril")),
            "parallel" => Some(include_str!("../std/parallel.tril")),
            "option" => Some(include_str!("../std/option.tril")),
            "cmp" => Some(include_str!("../std/cmp.tril")),
            "ops" => Some(include_str!("../std/ops.tril")),
            "time" => Some(include_str!("../std/time.tril")),
            "rand" => Some(include_str!("../std/rand.tril")),
            "math" => Some(include_str!("../std/math.tril")),
            "str" => Some(include_str!("../std/str.tril")),
            "collections" => Some(include_str!("../std/collections.tril")),
            "algo" => Some(include_str!("../std/algo.tril")),
            "test" => Some(include_str!("../std/test.tril")),
            "json" => Some(include_str!("../std/json.tril")),
            "net" => Some(include_str!("../std/net.tril")),
            "url" => Some(include_str!("../std/url.tril")),
            "http" => Some(include_str!("../std/http.tril")),
            "ws" => Some(include_str!("../std/ws.tril")),
            "quic" => Some(include_str!("../std/quic.tril")),
            _ => None,
        }
    } else {
        None
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LoadState {
    Visiting,
    Done,
}

type ModKey = (PackageId, Vec<String>);

struct PkgSourceView<'a> {
    source: &'a dyn ModuleSource,
    deps: &'a HashMap<String, PackageId>,
}

struct Loader<'a> {
    packages: Vec<PkgSourceView<'a>>,
    std_tlib_source: Option<crate::tlib_source::TlibModuleSource>,
    entry_key: Option<ModKey>,
    key_to_id: HashMap<ModKey, ModuleId>,
    parsed_cache: HashMap<ModKey, (Program, String, String)>,
    states: HashMap<ModuleId, LoadState>,
    stack: Vec<String>,
    modules: Vec<Option<LoadedModule>>,
    topo_order: Vec<ModuleId>,
}

impl<'a> Loader<'a> {
    fn is_reserved_std(path: &[String]) -> bool {
        path.first().is_some_and(|s| s == "std")
    }

    fn resolve_pkg_path(&self, cur_pkg: PackageId, raw_path: &[String]) -> Option<ModKey> {
        if raw_path.is_empty() {
            return None;
        }
        if Self::is_reserved_std(raw_path) {
            return Some((STD_PKG, raw_path.to_vec()));
        }
        if cur_pkg != STD_PKG
            && let Some(pkg) = self.packages.get(cur_pkg.0)
            && let Some(&dep_pkg) = pkg.deps.get(&raw_path[0])
        {
            let mod_path = if raw_path.len() == 1 {
                vec!["lib".to_string()]
            } else {
                raw_path[1..].to_vec()
            };
            return Some((dep_pkg, mod_path));
        }
        Some((cur_pkg, raw_path.to_vec()))
    }

    fn key_exists(&self, key: &ModKey) -> bool {
        let (pkg_id, path) = key;
        if path.is_empty() {
            return false;
        }
        if *pkg_id == STD_PKG {
            if let Some(std_src) = &self.std_tlib_source {
                return std_src.has_module(path);
            }
            return builtin_std_source(path).is_some();
        }
        if self.entry_key.as_ref() == Some(key) {
            return true;
        }
        self.packages
            .get(pkg_id.0)
            .is_some_and(|pkg| pkg.source.has_module(path))
    }

    fn read_and_parse(
        &mut self,
        key: &ModKey,
        raw_path: &[String],
        span: Span,
    ) -> Result<(Program, String, String), CompileError> {
        if let Some(cached) = self.parsed_cache.get(key) {
            return Ok(cached.clone());
        }
        let (pkg_id, path) = key;
        let (file_path, src, is_tlib_stub, dyna_dep) = if *pkg_id == STD_PKG {
            if let Some(std_src) = &self.std_tlib_source {
                let fp = std_src.display_path(path);
                let src = std_src.read_module(path).map_err(|_| {
                    CompileError::new(
                        span,
                        format!(
                            "unknown standard library module '{}' (reserved `std` namespace)",
                            path.join(".")
                        ),
                    )
                })?;
                (fp, src, true, None)
            } else {
                let src = builtin_std_source(path)
                    .ok_or_else(|| {
                        CompileError::new(
                            span,
                            format!(
                                "unknown standard library module '{}' (reserved `std` namespace)",
                                path.join(".")
                            ),
                        )
                    })?
                    .to_string();
                let fp = if path.len() >= 2 {
                    format!("std/{}.tril", path[1])
                } else {
                    format!("{}.tril", path.join("/"))
                };
                (fp, src, false, None)
            }
        } else {
            let pkg = self
                .packages
                .get(pkg_id.0)
                .ok_or_else(|| unknown_mod_err(raw_path, span))?;
            let fp = pkg.source.display_path(path);
            let is_stub = pkg.source.is_tlib_stub();
            let dyna_dep = pkg.source.dyna_dep_ref();
            let src = pkg
                .source
                .read_module(path)
                .map_err(|m| CompileError::new(span, m))?;
            (fp, src, is_stub, dyna_dep)
        };
        let tokens = lexer::tokenize(&src).map_err(|e| e.with_source(&file_path, &src))?;
        let mut prog = if is_tlib_stub {
            parser::parse_tlib_stub(tokens)
        } else {
            parser::parse(tokens)
        }
        .map_err(|e| e.with_source(&file_path, &src))?;
        if let Some(dep_ref) = dyna_dep {
            stamp_dyna_dep(&mut prog, &dep_ref);
        }
        let entry = (prog, file_path, src);
        self.parsed_cache.insert(key.clone(), entry.clone());
        Ok(entry)
    }

    fn has_pub_export(prog: &Program, sym: &str) -> bool {
        prog.items.iter().any(|item| match item {
            TopItem::Struct(d) => d.is_pub && d.name == sym,
            TopItem::Enum(d) => d.is_pub && d.name == sym,
            TopItem::Interface(d) => d.is_pub && d.name == sym,
            TopItem::TypeAlias(d) => d.is_pub && d.name == sym,
            TopItem::Extend(_) => false,
            TopItem::Func(d) => d.is_pub && d.receiver.is_none() && d.name == sym,
            TopItem::Binding(d) => d.is_pub && d.name == sym,
            TopItem::Use(u) => {
                u.is_pub
                    && match &u.kind {
                        UseKind::Path { alias } => {
                            let bound = alias
                                .as_deref()
                                .unwrap_or_else(|| u.path.last().map_or("", String::as_str));
                            bound == sym
                        }
                        UseKind::Group(items) => items
                            .iter()
                            .any(|it| it.alias.as_deref().unwrap_or(&it.name) == sym),
                        UseKind::Glob => false,
                    }
            }
        })
    }

    fn resolve_use_target(
        &mut self,
        cur_pkg: PackageId,
        u: &UseDecl,
    ) -> Result<(ModKey, String, ResolvedUseKind), CompileError> {
        if u.path.is_empty() {
            return Err(CompileError::new(u.span, "empty `use` path"));
        }
        match &u.kind {
            UseKind::Glob => {
                let Some(key) = self.resolve_pkg_path(cur_pkg, &u.path) else {
                    return Err(unknown_mod_err(&u.path, u.span));
                };
                if !self.key_exists(&key) {
                    return Err(unknown_mod_err(&u.path, u.span));
                }
                Ok((key, u.path.join("."), ResolvedUseKind::Glob))
            }
            UseKind::Group(items) => {
                let Some(key) = self.resolve_pkg_path(cur_pkg, &u.path) else {
                    return Err(unknown_mod_err(&u.path, u.span));
                };
                if !self.key_exists(&key) {
                    return Err(unknown_mod_err(&u.path, u.span));
                }
                Ok((key, u.path.join("."), ResolvedUseKind::Group(items.clone())))
            }
            UseKind::Path { alias } => {
                let full_key = self.resolve_pkg_path(cur_pkg, &u.path);
                let full_exists = full_key.as_ref().is_some_and(|k| self.key_exists(k));
                let parent_raw = &u.path[..u.path.len() - 1];
                let parent_key = if u.path.len() >= 2 {
                    self.resolve_pkg_path(cur_pkg, parent_raw)
                } else {
                    None
                };
                let parent_exists = parent_key.as_ref().is_some_and(|k| self.key_exists(k));
                if full_exists && !parent_exists {
                    let key = full_key.unwrap();
                    let short_name = u.path.last().unwrap().clone();
                    Ok((
                        key,
                        u.path.join("."),
                        ResolvedUseKind::Module {
                            full_path: u.path.clone(),
                            short_name,
                            alias: alias.clone(),
                        },
                    ))
                } else if !full_exists && parent_exists {
                    let key = parent_key.unwrap();
                    let sym = u.path.last().unwrap().clone();
                    Ok((
                        key,
                        parent_raw.join("."),
                        ResolvedUseKind::Symbol {
                            name: sym,
                            alias: alias.clone(),
                        },
                    ))
                } else if full_exists && parent_exists {
                    let key = full_key.unwrap();
                    let pkey = parent_key.unwrap();
                    let sym = u.path.last().unwrap();
                    let parent_prog = if self.entry_key.as_ref() == Some(&pkey) {
                        self.parsed_cache.get(&pkey).map(|(p, _, _)| p.clone())
                    } else {
                        Some(self.read_and_parse(&pkey, parent_raw, u.span)?.0)
                    };
                    if parent_prog
                        .as_ref()
                        .is_some_and(|p| Self::has_pub_export(p, sym))
                    {
                        return Err(CompileError::new(
                            u.span,
                            format!(
                                "ambiguous `use {}`: both module '{}' and public item '{}' in '{}' exist; use `{}.{{{}}}` to import the item",
                                u.path.join("."),
                                u.path.join("."),
                                sym,
                                parent_raw.join("."),
                                parent_raw.join("."),
                                sym
                            ),
                        ));
                    }
                    let short_name = u.path.last().unwrap().clone();
                    Ok((
                        key,
                        u.path.join("."),
                        ResolvedUseKind::Module {
                            full_path: u.path.clone(),
                            short_name,
                            alias: alias.clone(),
                        },
                    ))
                } else {
                    Err(unknown_mod_err(&u.path, u.span))
                }
            }
        }
    }

    fn alloc_mod_id(&mut self, key: &ModKey) -> ModuleId {
        if let Some(&id) = self.key_to_id.get(key) {
            return id;
        }
        let id = ModuleId(self.modules.len());
        self.modules.push(None);
        self.key_to_id.insert(key.clone(), id);
        id
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_module(
        &mut self,
        id: ModuleId,
        key: ModKey,
        display_name: String,
        file_path: String,
        source: String,
        program: Program,
    ) -> Result<(), CompileError> {
        if self.states.get(&id) == Some(&LoadState::Done) {
            return Ok(());
        }
        let cur_pkg = key.0;
        let path = key.1;
        self.states.insert(id, LoadState::Visiting);
        self.stack.push(display_name.clone());

        let mut imports = Vec::new();
        for item in &program.items {
            if let TopItem::Use(u) = item {
                let (target_key, target_disp, kind) = self
                    .resolve_use_target(cur_pkg, u)
                    .map_err(|e| e.with_source(&file_path, &source))?;
                let target_id = self.alloc_mod_id(&target_key);
                if self.states.get(&target_id) == Some(&LoadState::Visiting) {
                    let mut cycle = self.stack.clone();
                    cycle.push(target_disp);
                    return Err(CompileError::new(
                        u.span,
                        format!("circular module dependency: {}", cycle.join(" -> ")),
                    )
                    .with_source(&file_path, &source));
                }
                if self.states.get(&target_id) != Some(&LoadState::Done) {
                    let (dep_prog, dep_file, dep_src) = self
                        .read_and_parse(&target_key, &u.path, u.span)
                        .map_err(|e| e.with_source(&file_path, &source))?;
                    self.visit_module(
                        target_id,
                        target_key,
                        target_disp,
                        dep_file,
                        dep_src,
                        dep_prog,
                    )?;
                }
                imports.push(ResolvedUse {
                    is_pub: u.is_pub,
                    target_mod: target_id,
                    kind,
                    span: u.span,
                });
            }
        }

        self.stack.pop();
        self.states.insert(id, LoadState::Done);
        self.topo_order.push(id);
        self.modules[id.0] = Some(LoadedModule {
            id,
            pkg_id: cur_pkg,
            path,
            display_name,
            file_path,
            source,
            program,
            imports,
        });
        Ok(())
    }
}

fn unknown_mod_err(path: &[String], span: Span) -> CompileError {
    if Loader::is_reserved_std(path) {
        CompileError::new(
            span,
            format!(
                "unknown standard library module '{}' (reserved `std` namespace cannot be shadowed by user files)",
                path.join(".")
            ),
        )
    } else {
        CompileError::new(span, format!("module '{}' not found", path.join(".")))
    }
}

fn load_with_views(
    entry_src: &str,
    entry_stem: Option<&str>,
    entry_file: &str,
    root_pkg: PackageId,
    packages: Vec<PkgSourceView<'_>>,
    std_tlib_source: Option<crate::tlib_source::TlibModuleSource>,
) -> Result<LoadedGraph, CompileError> {
    let tokens = lexer::tokenize(entry_src).map_err(|e| e.with_source(entry_file, entry_src))?;
    let entry_prog = parser::parse(tokens).map_err(|e| e.with_source(entry_file, entry_src))?;
    let entry_path = if root_pkg == STD_PKG {
        vec!["std".to_string(), "lib".to_string()]
    } else {
        entry_stem.map_or_else(Vec::new, |s| vec![s.to_string()])
    };
    let entry_key = (root_pkg, entry_path.clone());
    let mut loader = Loader {
        packages,
        std_tlib_source,
        entry_key: entry_stem.map(|_| entry_key.clone()),
        key_to_id: HashMap::new(),
        parsed_cache: HashMap::new(),
        states: HashMap::new(),
        stack: Vec::new(),
        modules: Vec::new(),
        topo_order: Vec::new(),
    };
    if entry_stem.is_some() {
        loader.parsed_cache.insert(
            entry_key.clone(),
            (
                entry_prog.clone(),
                entry_file.to_string(),
                entry_src.to_string(),
            ),
        );
    }
    let entry_id = loader.alloc_mod_id(&entry_key);
    let disp = entry_stem.unwrap_or("<entry>").to_string();
    loader.visit_module(
        entry_id,
        entry_key,
        disp,
        entry_file.to_string(),
        entry_src.to_string(),
        entry_prog,
    )?;

    let opt_key = (STD_PKG, vec!["std".to_string(), "option".to_string()]);
    if !loader.key_to_id.contains_key(&opt_key) {
        let opt_id = loader.alloc_mod_id(&opt_key);
        let (opt_prog, opt_file, opt_src) =
            loader.read_and_parse(&opt_key, &opt_key.1, Span::default())?;
        loader.visit_module(
            opt_id,
            opt_key,
            "std.option".to_string(),
            opt_file,
            opt_src,
            opt_prog,
        )?;
    }

    let modules = loader
        .modules
        .into_iter()
        .map(|m| m.expect("every allocated module visited"))
        .collect();

    Ok(LoadedGraph {
        modules,
        topo_order: loader.topo_order,
        entry_id,
        tlib_archives: Vec::new(),
    })
}

fn collect_tlib_archives_topo(
    graph: &PackageGraph,
) -> Vec<std::sync::Arc<tasm::tlib::TlibArchive>> {
    let mut visited = vec![false; graph.packages.len()];
    let mut out = Vec::new();
    fn visit(
        idx: usize,
        graph: &PackageGraph,
        visited: &mut [bool],
        out: &mut Vec<std::sync::Arc<tasm::tlib::TlibArchive>>,
    ) {
        if idx >= graph.packages.len() || visited[idx] {
            return;
        }
        visited[idx] = true;
        let pkg = &graph.packages[idx];
        let mut dep_ids: Vec<(&String, PackageId)> =
            pkg.deps.iter().map(|(k, &v)| (k, v)).collect();
        dep_ids.sort_by(|a, b| a.0.cmp(b.0));
        for (_, dep) in dep_ids {
            visit(dep.0, graph, visited, out);
        }
        if let Some(archive) = &pkg.tlib_archive {
            out.push(std::sync::Arc::clone(archive));
        }
    }
    visit(graph.root.0, graph, &mut visited, &mut out);
    // Include any non-reachable `.tlib` packages if registered in graph (rare).
    for idx in 0..graph.packages.len() {
        visit(idx, graph, &mut visited, &mut out);
    }
    out
}

fn archive_needs_std(archive: &tasm::tlib::TlibArchive, std_arc: &tasm::tlib::TlibArchive) -> bool {
    let std_exports: std::collections::HashSet<&str> =
        std_arc.exports.iter().map(|e| e.name.as_str()).collect();
    archive
        .imports
        .iter()
        .any(|imp| std_exports.contains(imp.name.as_str()))
}

pub fn load_std_bundle_graph() -> Result<LoadedGraph, CompileError> {
    use std::fmt::Write;
    let mut entry_src = String::new();
    for name in STD_MODULES {
        let _ = writeln!(entry_src, "use std.{name}");
    }
    load_with_views(
        &entry_src,
        Some("lib"),
        "<std:lib>",
        STD_PKG,
        Vec::new(),
        None,
    )
}

pub fn load_program_with_packages(
    entry_src: &str,
    entry_stem: Option<&str>,
    entry_file: &str,
    graph: &PackageGraph,
) -> Result<LoadedGraph, CompileError> {
    let views = graph
        .packages
        .iter()
        .map(|pkg| PkgSourceView {
            source: pkg.source.as_ref(),
            deps: &pkg.deps,
        })
        .collect();
    let std_src = graph
        .std_tlib
        .as_deref()
        .map(|arc| crate::tlib_source::TlibModuleSource::new("std", arc));
    let mut loaded = load_with_views(
        entry_src, entry_stem, entry_file, graph.root, views, std_src,
    )?;
    let mut tlib_archives = collect_tlib_archives_topo(graph);
    if let Some(std_arc) = &graph.std_tlib {
        let uses_std_mod = loaded
            .modules
            .iter()
            .any(|m| m.pkg_id == STD_PKG && m.path.as_slice() != ["std", "option"]);
        let uses_std_sym =
            uses_std_mod || tlib_archives.iter().any(|a| archive_needs_std(a, std_arc));
        if uses_std_sym
            && !tlib_archives
                .iter()
                .any(|a| a.meta.content_hash == std_arc.meta.content_hash)
        {
            tlib_archives.insert(0, std::sync::Arc::clone(std_arc));
        }
    }
    loaded.tlib_archives = tlib_archives;
    Ok(loaded)
}

pub fn load_program_with_file(
    entry_src: &str,
    entry_stem: Option<&str>,
    entry_file: &str,
    source: &dyn ModuleSource,
) -> Result<LoadedGraph, CompileError> {
    let empty_deps = HashMap::new();
    let views = vec![PkgSourceView {
        source,
        deps: &empty_deps,
    }];
    load_with_views(entry_src, entry_stem, entry_file, PackageId(0), views, None)
}

pub fn load_program(
    entry_src: &str,
    entry_stem: Option<&str>,
    source: &dyn ModuleSource,
) -> Result<LoadedGraph, CompileError> {
    let entry_file = entry_stem.map_or_else(|| "<entry>".to_string(), |s| format!("{s}.tril"));
    load_program_with_file(entry_src, entry_stem, &entry_file, source)
}
