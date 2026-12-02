//! `tril` — Compiler library for the Tril balanced-ternary language targeting BTVM TCIM.

pub mod ast;
pub mod btf_lit;
pub mod check;
pub mod codegen;
pub mod diag;
pub mod hir;
pub mod lexer;
pub mod lower;
pub mod mir;
pub mod module;
pub mod opt;
pub mod parser;
pub mod span;
pub mod types;

use std::fs;
use std::path::{Path, PathBuf};

use btvm::tef::TefProgram;

use crate::diag::CompileError;
use crate::mir::MirProgram;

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
    let entry_src = fs::read_to_string(entry_path).map_err(|e| {
        CompileError::new(
            span::Span::default(),
            format!("failed to read '{}': {e}", entry_path.display()),
        )
    })?;
    let root_dir = entry_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let stem = entry_path.file_stem().and_then(|s| s.to_str());
    let entry_file = entry_path.display().to_string();
    let fs_source = module::FsModuleSource { root_dir };
    let graph = module::load_program_with_file(&entry_src, stem, &entry_file, &fs_source)?;
    check::check_loaded_graph(&graph)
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
