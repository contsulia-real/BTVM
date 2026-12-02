//! Multi-module / multi-file DAG loader, `use` resolution, and reserved `std.*` namespace.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use crate::ast::{Program, TopItem, UseDecl, UseGroupItem, UseKind};
use crate::diag::CompileError;
use crate::lexer;
use crate::parser;
use crate::span::Span;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ModuleId(pub usize);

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
}

pub trait ModuleSource {
    fn has_module(&self, path: &[String]) -> bool;
    fn read_module(&self, path: &[String]) -> Result<String, String>;
    fn display_path(&self, path: &[String]) -> String {
        format!("{}.tril", path.join("/"))
    }
}

pub struct EmptyModuleSource;

impl ModuleSource for EmptyModuleSource {
    fn has_module(&self, _path: &[String]) -> bool {
        false
    }

    fn read_module(&self, path: &[String]) -> Result<String, String> {
        Err(format!("module '{}' not found", path.join(".")))
    }
}

pub struct FsModuleSource {
    pub root_dir: PathBuf,
}

impl FsModuleSource {
    fn resolve_path(&self, path: &[String]) -> Result<PathBuf, String> {
        if path.is_empty() {
            return Err("empty module path".to_string());
        }
        let mut p = self.root_dir.clone();
        for (i, seg) in path.iter().enumerate() {
            if seg.is_empty() || seg == "." || seg == ".." || seg.contains(['/', '\\']) {
                return Err(format!("invalid module path segment '{seg}'"));
            }
            if i + 1 == path.len() {
                p.push(format!("{seg}.tril"));
            } else {
                p.push(seg);
            }
        }
        Ok(p)
    }
}

impl ModuleSource for FsModuleSource {
    fn has_module(&self, path: &[String]) -> bool {
        self.resolve_path(path).is_ok_and(|p| p.is_file())
    }

    fn read_module(&self, path: &[String]) -> Result<String, String> {
        let p = self.resolve_path(path)?;
        fs::read_to_string(&p).map_err(|e| format!("failed to read '{}': {e}", p.display()))
    }

    fn display_path(&self, path: &[String]) -> String {
        self.resolve_path(path).map_or_else(
            |_| format!("{}.tril", path.join("/")),
            |p| p.display().to_string(),
        )
    }
}

pub struct MemoryModuleSource {
    modules: HashMap<String, String>,
}

impl MemoryModuleSource {
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        let mut modules = HashMap::new();
        for (name, src) in pairs {
            modules.insert((*name).to_string(), (*src).to_string());
        }
        Self { modules }
    }
}

impl ModuleSource for MemoryModuleSource {
    fn has_module(&self, path: &[String]) -> bool {
        self.modules.contains_key(&path.join("."))
    }

    fn read_module(&self, path: &[String]) -> Result<String, String> {
        let key = path.join(".");
        self.modules
            .get(&key)
            .cloned()
            .ok_or_else(|| format!("module '{key}' not found"))
    }
}

/// Built-in reserved `std.*` modules.
pub fn builtin_std_source(path: &[String]) -> Option<&'static str> {
    if path.len() == 2 && path[0] == "std" {
        match path[1].as_str() {
            "sys" => Some(include_str!("../std/sys.tril")),
            "io" => Some(include_str!("../std/io.tril")),
            "fs" => Some(include_str!("../std/fs.tril")),
            "env" => Some(include_str!("../std/env.tril")),
            "parallel" => Some(include_str!("../std/parallel.tril")),
            "option" => Some(include_str!("../std/option.tril")),
            "math" => Some(include_str!("../std/math.tril")),
            "str" => Some(include_str!("../std/str.tril")),
            "collections" => Some(include_str!("../std/collections.tril")),
            "algo" => Some(include_str!("../std/algo.tril")),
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

struct Loader<'a> {
    source: &'a dyn ModuleSource,
    entry_stem: Option<Vec<String>>,
    path_to_id: HashMap<Vec<String>, ModuleId>,
    parsed_cache: HashMap<Vec<String>, (Program, String, String)>,
    states: HashMap<ModuleId, LoadState>,
    stack: Vec<String>,
    modules: Vec<Option<LoadedModule>>,
    topo_order: Vec<ModuleId>,
}

impl<'a> Loader<'a> {
    fn is_reserved_std(path: &[String]) -> bool {
        path.first().is_some_and(|s| s == "std")
    }

    fn mod_exists(&self, path: &[String]) -> bool {
        if path.is_empty() {
            return false;
        }
        if Self::is_reserved_std(path) {
            return builtin_std_source(path).is_some();
        }
        if self.entry_stem.as_deref() == Some(path) {
            return true;
        }
        self.source.has_module(path)
    }

    fn read_and_parse(
        &mut self,
        path: &[String],
        span: Span,
    ) -> Result<(Program, String, String), CompileError> {
        if let Some(cached) = self.parsed_cache.get(path) {
            return Ok(cached.clone());
        }
        let (file_path, src) = if Self::is_reserved_std(path) {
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
            (fp, src)
        } else {
            let fp = self.source.display_path(path);
            let src = self
                .source
                .read_module(path)
                .map_err(|m| CompileError::new(span, m))?;
            (fp, src)
        };
        let tokens = lexer::tokenize(&src).map_err(|e| e.with_source(&file_path, &src))?;
        let prog = parser::parse(tokens).map_err(|e| e.with_source(&file_path, &src))?;
        let entry = (prog, file_path, src);
        self.parsed_cache.insert(path.to_vec(), entry.clone());
        Ok(entry)
    }

    fn has_pub_export(prog: &Program, sym: &str) -> bool {
        prog.items.iter().any(|item| match item {
            TopItem::Struct(d) => d.is_pub && d.name == sym,
            TopItem::Enum(d) => d.is_pub && d.name == sym,
            TopItem::Interface(d) => d.is_pub && d.name == sym,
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
        u: &UseDecl,
    ) -> Result<(Vec<String>, ResolvedUseKind), CompileError> {
        if u.path.is_empty() {
            return Err(CompileError::new(u.span, "empty `use` path"));
        }
        match &u.kind {
            UseKind::Glob => {
                if !self.mod_exists(&u.path) {
                    return Err(unknown_mod_err(&u.path, u.span));
                }
                Ok((u.path.clone(), ResolvedUseKind::Glob))
            }
            UseKind::Group(items) => {
                if !self.mod_exists(&u.path) {
                    return Err(unknown_mod_err(&u.path, u.span));
                }
                Ok((u.path.clone(), ResolvedUseKind::Group(items.clone())))
            }
            UseKind::Path { alias } => {
                let full_exists = self.mod_exists(&u.path);
                let parent_exists =
                    u.path.len() >= 2 && self.mod_exists(&u.path[..u.path.len() - 1]);
                if full_exists && !parent_exists {
                    let short_name = u.path.last().unwrap().clone();
                    Ok((
                        u.path.clone(),
                        ResolvedUseKind::Module {
                            full_path: u.path.clone(),
                            short_name,
                            alias: alias.clone(),
                        },
                    ))
                } else if !full_exists && parent_exists {
                    let mod_path = u.path[..u.path.len() - 1].to_vec();
                    let sym = u.path.last().unwrap().clone();
                    Ok((
                        mod_path,
                        ResolvedUseKind::Symbol {
                            name: sym,
                            alias: alias.clone(),
                        },
                    ))
                } else if full_exists && parent_exists {
                    let mod_path = u.path[..u.path.len() - 1].to_vec();
                    let sym = u.path.last().unwrap();
                    let parent_prog = if self.entry_stem.as_deref() == Some(mod_path.as_slice()) {
                        self.parsed_cache.get(&mod_path).map(|(p, _, _)| p.clone())
                    } else {
                        Some(self.read_and_parse(&mod_path, u.span)?.0)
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
                                mod_path.join("."),
                                mod_path.join("."),
                                sym
                            ),
                        ));
                    }
                    let short_name = u.path.last().unwrap().clone();
                    Ok((
                        u.path.clone(),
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

    fn alloc_mod_id(&mut self, path: &[String]) -> ModuleId {
        if let Some(&id) = self.path_to_id.get(path) {
            return id;
        }
        let id = ModuleId(self.modules.len());
        self.modules.push(None);
        self.path_to_id.insert(path.to_vec(), id);
        id
    }

    fn visit_module(
        &mut self,
        id: ModuleId,
        path: Vec<String>,
        display_name: String,
        file_path: String,
        source: String,
        program: Program,
    ) -> Result<(), CompileError> {
        if self.states.get(&id) == Some(&LoadState::Done) {
            return Ok(());
        }
        self.states.insert(id, LoadState::Visiting);
        self.stack.push(display_name.clone());

        let mut imports = Vec::new();
        for item in &program.items {
            if let TopItem::Use(u) = item {
                let (target_path, kind) = self
                    .resolve_use_target(u)
                    .map_err(|e| e.with_source(&file_path, &source))?;
                let target_id = self.alloc_mod_id(&target_path);
                if self.states.get(&target_id) == Some(&LoadState::Visiting) {
                    let target_name = target_path.join(".");
                    let mut cycle = self.stack.clone();
                    cycle.push(target_name);
                    return Err(CompileError::new(
                        u.span,
                        format!("circular module dependency: {}", cycle.join(" -> ")),
                    )
                    .with_source(&file_path, &source));
                }
                if self.states.get(&target_id) != Some(&LoadState::Done) {
                    let (dep_prog, dep_file, dep_src) =
                        self.read_and_parse(&target_path, u.span)
                            .map_err(|e| e.with_source(&file_path, &source))?;
                    let dep_disp = target_path.join(".");
                    self.visit_module(
                        target_id,
                        target_path,
                        dep_disp,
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

pub fn load_program_with_file(
    entry_src: &str,
    entry_stem: Option<&str>,
    entry_file: &str,
    source: &dyn ModuleSource,
) -> Result<LoadedGraph, CompileError> {
    let tokens = lexer::tokenize(entry_src).map_err(|e| e.with_source(entry_file, entry_src))?;
    let entry_prog = parser::parse(tokens).map_err(|e| e.with_source(entry_file, entry_src))?;
    let entry_path = entry_stem.map_or_else(Vec::new, |s| vec![s.to_string()]);
    let mut loader = Loader {
        source,
        entry_stem: entry_stem.map(|s| vec![s.to_string()]),
        path_to_id: HashMap::new(),
        parsed_cache: HashMap::new(),
        states: HashMap::new(),
        stack: Vec::new(),
        modules: Vec::new(),
        topo_order: Vec::new(),
    };
    if !entry_path.is_empty() {
        loader.parsed_cache.insert(
            entry_path.clone(),
            (
                entry_prog.clone(),
                entry_file.to_string(),
                entry_src.to_string(),
            ),
        );
    }
    let entry_id = loader.alloc_mod_id(&entry_path);
    let disp = entry_stem.unwrap_or("<entry>").to_string();
    loader.visit_module(
        entry_id,
        entry_path,
        disp,
        entry_file.to_string(),
        entry_src.to_string(),
        entry_prog,
    )?;

    let modules = loader
        .modules
        .into_iter()
        .map(|m| m.expect("every allocated module visited"))
        .collect();

    Ok(LoadedGraph {
        modules,
        topo_order: loader.topo_order,
        entry_id,
    })
}

pub fn load_program(
    entry_src: &str,
    entry_stem: Option<&str>,
    source: &dyn ModuleSource,
) -> Result<LoadedGraph, CompileError> {
    let entry_file = entry_stem.map_or_else(|| "<entry>".to_string(), |s| format!("{s}.tril"));
    load_program_with_file(entry_src, entry_stem, &entry_file, source)
}
