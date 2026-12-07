//! `tril` — Compiler library for the Tril balanced-ternary language targeting BTVM TCIM.

pub mod ast;
pub mod btf_lit;
pub mod check;
pub mod codegen;
pub mod diag;
pub mod fmt;
pub mod hir;
pub mod lexer;
pub mod lower;
pub mod mir;
pub mod module;
pub mod opt;
pub mod parser;
pub mod span;
pub mod stdlib;
pub mod tlib_abi;
pub mod tlib_emit;
pub mod tlib_source;
pub mod types;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use btvm::tef::TefProgram;

pub use crate::check::CompileKind;
use crate::diag::CompileError;
use crate::mir::MirProgram;
pub use crate::module::{PackageGraph, PackageId, PackageSpec};
pub use btvm::dyna::DynaImage;
pub use btvm::{perm, pkg_meta, tef};
pub use tasm::tlib::TlibArchive;

/// Precompiled `.tlib` package input for package graph construction.
#[derive(Clone, Debug)]
pub struct TlibDepSpec {
    pub name: String,
    pub archive: Arc<tasm::tlib::TlibArchive>,
}

/// Precompiled `.dyna` shared library input for implicit DLL linking (`--dyna`).
#[derive(Clone, Debug)]
pub struct DynaDepSpec {
    pub name: String,
    pub runtime_name: String,
    pub version_req: Option<String>,
    pub image: Arc<DynaImage>,
}

/// Builds a two-layer `PackageGraph` for CLI `--lib <name>=<dir>` invocations.
pub fn build_simple_package_graph(root_dir: PathBuf, libs: &[(String, PathBuf)]) -> PackageGraph {
    build_simple_package_graph_with_tlibs(root_dir, libs, &[])
}

/// Builds a two-layer `PackageGraph` combining `--lib` source dirs and `--tlib` archives.
pub fn build_simple_package_graph_with_tlibs(
    root_dir: PathBuf,
    libs: &[(String, PathBuf)],
    tlibs: &[TlibDepSpec],
) -> PackageGraph {
    build_simple_package_graph_with_deps(root_dir, libs, tlibs, &[])
}

/// Builds a two-layer `PackageGraph` combining `--lib`, `--tlib`, and `--dyna` dependencies.
pub fn build_simple_package_graph_with_deps(
    root_dir: PathBuf,
    libs: &[(String, PathBuf)],
    tlibs: &[TlibDepSpec],
    dynas: &[DynaDepSpec],
) -> PackageGraph {
    let mut deps = HashMap::new();
    let mut packages = Vec::with_capacity(libs.len() + tlibs.len() + dynas.len() + 1);
    packages.push(PackageSpec {
        id: PackageId(0),
        name: String::new(),
        source: Box::new(module::FsModuleSource { root_dir }),
        deps: HashMap::new(),
        tlib_archive: None,
    });
    for (alias, dir) in libs {
        let pkg_id = PackageId(packages.len());
        deps.insert(alias.clone(), pkg_id);
        packages.push(PackageSpec {
            id: pkg_id,
            name: alias.clone(),
            source: Box::new(module::FsModuleSource {
                root_dir: dir.clone(),
            }),
            deps: HashMap::new(),
            tlib_archive: None,
        });
    }
    for tlib in tlibs {
        let pkg_id = PackageId(packages.len());
        deps.insert(tlib.name.clone(), pkg_id);
        packages.push(PackageSpec {
            id: pkg_id,
            name: tlib.name.clone(),
            source: Box::new(tlib_source::TlibModuleSource::new(
                &tlib.name,
                &tlib.archive,
            )),
            deps: HashMap::new(),
            tlib_archive: Some(Arc::clone(&tlib.archive)),
        });
    }
    for dyna in dynas {
        let pkg_id = PackageId(packages.len());
        deps.insert(dyna.name.clone(), pkg_id);
        packages.push(PackageSpec {
            id: pkg_id,
            name: dyna.name.clone(),
            source: Box::new(tlib_source::DynaModuleSource::with_version_req(
                &dyna.name,
                dyna.version_req.clone(),
                &dyna.image,
            )),
            deps: HashMap::new(),
            tlib_archive: None,
        });
    }
    packages[0].deps = deps;
    PackageGraph {
        root: PackageId(0),
        packages,
        std_tlib: None,
    }
}

fn read_entry_parts(entry_path: &Path) -> Result<(String, Option<String>, String), CompileError> {
    let entry_src = fs::read_to_string(entry_path).map_err(|e| {
        CompileError::new(
            span::Span::default(),
            format!("failed to read '{}': {e}", entry_path.display()),
        )
    })?;
    let stem = entry_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string);
    let entry_file = entry_path.display().to_string();
    Ok((entry_src, stem, entry_file))
}

/// Parses and type-checks a single Tril source file without external modules.
pub fn check(source: &str) -> Result<hir::TypedProgram, CompileError> {
    let graph = module::load_program(source, None, &module::EmptyModuleSource)?;
    check::check_loaded_graph(&graph)
}

/// Parses and type-checks a multi-module Tril program from in-memory modules.
pub fn check_modules(
    entry_src: &str,
    modules: &[(&str, &str)],
) -> Result<hir::TypedProgram, CompileError> {
    let source = module::MemoryModuleSource::from_pairs(modules);
    let graph = module::load_program(entry_src, None, &source)?;
    check::check_loaded_graph(&graph)
}

/// Parses and type-checks a Tril entry file and its imported module DAG on disk.
pub fn check_file(entry_path: &Path) -> Result<hir::TypedProgram, CompileError> {
    let (entry_src, stem, entry_file) = read_entry_parts(entry_path)?;
    let root_dir = entry_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let fs_source = module::FsModuleSource { root_dir };
    let graph =
        module::load_program_with_file(&entry_src, stem.as_deref(), &entry_file, &fs_source)?;
    check::check_loaded_graph(&graph)
}

/// Parses and type-checks a Tril entry file against an explicit package dependency graph.
pub fn check_file_with_packages(
    entry_path: &Path,
    packages: &PackageGraph,
    kind: CompileKind,
) -> Result<hir::TypedProgram, CompileError> {
    let (entry_src, stem, entry_file) = read_entry_parts(entry_path)?;
    let graph =
        module::load_program_with_packages(&entry_src, stem.as_deref(), &entry_file, packages)?;
    check::check_loaded_graph_with_kind(&graph, kind)
}

/// Compiles Tril source code through Place-based TCIM-MIR.
pub fn compile_to_mir(source: &str) -> Result<MirProgram, CompileError> {
    let typed = check(source)?;
    let mut mir = lower::lower_program(&typed);
    opt::optimize_program(&mut mir);
    Ok(mir)
}

/// Compiles multi-module in-memory Tril sources through Place-based TCIM-MIR.
pub fn compile_modules_to_mir(
    entry_src: &str,
    modules: &[(&str, &str)],
) -> Result<MirProgram, CompileError> {
    let typed = check_modules(entry_src, modules)?;
    let mut mir = lower::lower_program(&typed);
    opt::optimize_program(&mut mir);
    Ok(mir)
}

/// Compiles a Tril file and its imported modules through Place-based TCIM-MIR.
pub fn compile_file_to_mir(entry_path: &Path) -> Result<MirProgram, CompileError> {
    let typed = check_file(entry_path)?;
    let mut mir = lower::lower_program(&typed);
    opt::optimize_program(&mut mir);
    Ok(mir)
}

/// Compiles a Tril file with external package dependencies through Place-based TCIM-MIR.
pub fn compile_file_to_mir_with_packages(
    entry_path: &Path,
    packages: &PackageGraph,
) -> Result<MirProgram, CompileError> {
    let typed = check_file_with_packages(entry_path, packages, CompileKind::Bin)?;
    let mut mir = lower::lower_program(&typed);
    opt::optimize_program(&mut mir);
    Ok(mir)
}

/// Compiles Tril source code to readable BTVM TASM assembly text.
pub fn compile_to_tasm(source: &str) -> Result<String, CompileError> {
    let mir = compile_to_mir(source)?;
    Ok(codegen::emit_tasm(&mir))
}

/// Compiles multi-module in-memory Tril sources to readable BTVM TASM assembly text.
pub fn compile_modules_to_tasm(
    entry_src: &str,
    modules: &[(&str, &str)],
) -> Result<String, CompileError> {
    let mir = compile_modules_to_mir(entry_src, modules)?;
    Ok(codegen::emit_tasm(&mir))
}

/// Compiles a Tril file and its imported modules to readable BTVM TASM assembly text.
pub fn compile_file_to_tasm(entry_path: &Path) -> Result<String, CompileError> {
    let mir = compile_file_to_mir(entry_path)?;
    Ok(codegen::emit_tasm(&mir))
}

/// Compiles a Tril file with external package dependencies to TASM assembly text.
pub fn compile_file_to_tasm_with_packages(
    entry_path: &Path,
    packages: &PackageGraph,
) -> Result<String, CompileError> {
    let mir = compile_file_to_mir_with_packages(entry_path, packages)?;
    Ok(codegen::emit_tasm(&mir))
}

fn assemble_tasm(tasm: &str) -> Result<TefProgram, CompileError> {
    tasm::assemble(tasm).map_err(|err| {
        CompileError::new(
            span::Span::default(),
            format!("internal assembler error: {err}\n--- emitted TASM ---\n{tasm}"),
        )
    })
}

fn assemble_tasm_with_map(tasm: &str) -> Result<(TefProgram, String), CompileError> {
    tasm::assemble_with_map(tasm).map_err(|err| {
        CompileError::new(
            span::Span::default(),
            format!("internal assembler error: {err}\n--- emitted TASM ---\n{tasm}"),
        )
    })
}

fn encode_tef_bytes(program: &TefProgram) -> Result<Vec<u8>, CompileError> {
    program
        .to_bytes()
        .map_err(|err| CompileError::new(span::Span::default(), format!("TEF encode error: {err}")))
}

/// Compiles Tril source code to an executable in-memory TEF program image.
pub fn compile_to_tef(source: &str) -> Result<TefProgram, CompileError> {
    let tasm = compile_to_tasm(source)?;
    assemble_tasm(&tasm)
}

/// Compiles multi-module in-memory Tril sources to an executable TEF program image.
pub fn compile_modules_to_tef(
    entry_src: &str,
    modules: &[(&str, &str)],
) -> Result<TefProgram, CompileError> {
    let tasm = compile_modules_to_tasm(entry_src, modules)?;
    assemble_tasm(&tasm)
}

/// Compiles a Tril file and its imported modules to an executable TEF program image.
pub fn compile_file_to_tef(entry_path: &Path) -> Result<TefProgram, CompileError> {
    let tasm = compile_file_to_tasm(entry_path)?;
    assemble_tasm(&tasm)
}

/// Compiles Tril source code to serialized TEF binary bytes.
pub fn compile_to_tef_bytes(source: &str) -> Result<Vec<u8>, CompileError> {
    let program = compile_to_tef(source)?;
    encode_tef_bytes(&program)
}

/// Compiles Tril source code to serialized TEF bytes and a symbol/source-line map.
pub fn compile_to_tef_bytes_with_map(source: &str) -> Result<(Vec<u8>, String), CompileError> {
    let tasm = compile_to_tasm(source)?;
    let (program, map) = assemble_tasm_with_map(&tasm)?;
    let bytes = encode_tef_bytes(&program)?;
    Ok((bytes, map))
}

/// Compiles a Tril file and its imported modules to serialized TEF binary bytes.
pub fn compile_file_to_tef_bytes(entry_path: &Path) -> Result<Vec<u8>, CompileError> {
    let program = compile_file_to_tef(entry_path)?;
    encode_tef_bytes(&program)
}

/// Compiles a Tril file and its imported modules to serialized TEF bytes and a symbol/source-line map.
pub fn compile_file_to_tef_bytes_with_map(
    entry_path: &Path,
) -> Result<(Vec<u8>, String), CompileError> {
    let tasm = compile_file_to_tasm(entry_path)?;
    let (program, map) = assemble_tasm_with_map(&tasm)?;
    let bytes = encode_tef_bytes(&program)?;
    Ok((bytes, map))
}

/// Compiles a Tril library entry file with external package dependencies to serialized `.tlib` bytes.
/// Compiles a Tril file with external package dependencies to a serialized `.tlib` archive.
pub fn compile_file_to_tlib_bytes_with_packages(
    entry_path: &Path,
    pkg_name: &str,
    packages: &PackageGraph,
) -> Result<Vec<u8>, CompileError> {
    compile_file_to_tlib_bytes_with_meta_and_packages(
        entry_path,
        btvm::pkg_meta::PackageMeta::new(
            pkg_name,
            btvm::pkg_meta::SemVer::ZERO_ONE_ZERO,
            btvm::pkg_meta::ContentHash::ZERO,
        ),
        packages,
    )
}

/// Like `compile_file_to_tlib_bytes_with_packages`, embedding explicit `PackageMeta` and finalized hash.
pub fn compile_file_to_tlib_bytes_with_meta_and_packages(
    entry_path: &Path,
    meta: btvm::pkg_meta::PackageMeta,
    packages: &PackageGraph,
) -> Result<Vec<u8>, CompileError> {
    let (entry_src, stem, entry_file) = read_entry_parts(entry_path)?;
    let graph =
        module::load_program_with_packages(&entry_src, stem.as_deref(), &entry_file, packages)?;
    let archive = tlib_emit::compile_graph_to_tlib_with_meta(&graph, meta)?;
    archive.to_bytes().map_err(|err| {
        CompileError::new(span::Span::default(), format!("TLIB encode error: {err}"))
    })
}

/// Compiles a Tril library entry file with external package dependencies to serialized `.dyna` bytes.
pub fn compile_file_to_dyna_bytes_with_packages(
    entry_path: &Path,
    pkg_name: &str,
    packages: &PackageGraph,
) -> Result<Vec<u8>, CompileError> {
    compile_file_to_dyna_bytes_with_meta_and_packages(
        entry_path,
        btvm::pkg_meta::PackageMeta::new(
            pkg_name,
            btvm::pkg_meta::SemVer::ZERO_ONE_ZERO,
            btvm::pkg_meta::ContentHash::ZERO,
        ),
        packages,
    )
}

/// Like `compile_file_to_dyna_bytes_with_packages`, embedding explicit `PackageMeta` and finalized hash.
pub fn compile_file_to_dyna_bytes_with_meta_and_packages(
    entry_path: &Path,
    meta: btvm::pkg_meta::PackageMeta,
    packages: &PackageGraph,
) -> Result<Vec<u8>, CompileError> {
    let (entry_src, stem, entry_file) = read_entry_parts(entry_path)?;
    let graph =
        module::load_program_with_packages(&entry_src, stem.as_deref(), &entry_file, packages)?;
    let image = tlib_emit::compile_graph_to_dyna_with_meta(&graph, meta)?;
    image.to_bytes().map_err(|err| {
        CompileError::new(span::Span::default(), format!("DYNA encode error: {err}"))
    })
}

/// Compiles a Tril file with external package dependencies to serialized TEF binary bytes.
pub fn compile_file_to_tef_bytes_with_packages(
    entry_path: &Path,
    packages: &PackageGraph,
) -> Result<Vec<u8>, CompileError> {
    let (bytes, _) = compile_file_to_tef_bytes_with_map_and_packages(entry_path, packages)?;
    Ok(bytes)
}

/// Like `compile_file_to_tef_bytes_with_packages`, attaching optional `PackageMeta` (producing TEF v2).
pub fn compile_file_to_tef_bytes_with_meta_and_packages(
    entry_path: &Path,
    meta: Option<btvm::pkg_meta::PackageMeta>,
    packages: &PackageGraph,
) -> Result<Vec<u8>, CompileError> {
    let (bytes, _) =
        compile_file_to_tef_bytes_with_map_meta_and_packages(entry_path, meta, packages)?;
    Ok(bytes)
}

/// Compiles a Tril file with external package dependencies to TEF bytes and a symbol/source-line map.
pub fn compile_file_to_tef_bytes_with_map_and_packages(
    entry_path: &Path,
    packages: &PackageGraph,
) -> Result<(Vec<u8>, String), CompileError> {
    compile_file_to_tef_bytes_with_map_meta_and_packages(entry_path, None, packages)
}

/// Like `compile_file_to_tef_bytes_with_map_and_packages`, attaching optional `PackageMeta` and finalized hash.
pub fn compile_file_to_tef_bytes_with_map_meta_and_packages(
    entry_path: &Path,
    meta: Option<btvm::pkg_meta::PackageMeta>,
    packages: &PackageGraph,
) -> Result<(Vec<u8>, String), CompileError> {
    compile_file_to_tef_bytes_with_map_meta_perms_and_packages(
        entry_path,
        meta,
        &btvm::perm::PermissionManifest::default(),
        packages,
    )
}

/// Like `compile_file_to_tef_bytes_with_map_meta_and_packages`, also embedding a `PermissionManifest`.
pub fn compile_file_to_tef_bytes_with_map_meta_perms_and_packages(
    entry_path: &Path,
    meta: Option<btvm::pkg_meta::PackageMeta>,
    permissions: &btvm::perm::PermissionManifest,
    packages: &PackageGraph,
) -> Result<(Vec<u8>, String), CompileError> {
    let (entry_src, stem, entry_file) = read_entry_parts(entry_path)?;
    let graph =
        module::load_program_with_packages(&entry_src, stem.as_deref(), &entry_file, packages)?;
    let typed = check::check_loaded_graph_with_kind(&graph, CompileKind::Bin)?;
    let mut mir = lower::lower_program(&typed);
    opt::optimize_program(&mut mir);
    let (mut program, map) = if graph.tlib_archives.is_empty() {
        let tasm = codegen::emit_tasm_with_meta(&mir, meta.as_ref());
        assemble_tasm_with_map(&tasm)?
    } else {
        tlib_emit::compile_graph_to_tef_via_linker_with_meta(&graph, &mir, meta.as_ref())?
    };
    if !permissions.is_empty() {
        program.permissions = permissions.clone();
        if program.meta.is_none() {
            program.meta = Some(meta.unwrap_or_else(btvm::pkg_meta::PackageMeta::default_unnamed));
        }
    }
    if program.meta.is_some() {
        program.finalize_hash().map_err(|err| {
            CompileError::new(span::Span::default(), format!("TEF hash error: {err}"))
        })?;
    }
    let bytes = encode_tef_bytes(&program)?;
    Ok((bytes, map))
}
