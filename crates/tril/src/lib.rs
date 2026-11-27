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
pub mod parser;
pub mod span;
pub mod types;

use btvm::tef::TefProgram;

use crate::diag::CompileError;
use crate::mir::MirProgram;

/// Parses and type-checks a Tril source file without emitting MIR or TASM.
pub fn check(source: &str) -> Result<hir::TypedProgram, CompileError> {
    let tokens = lexer::tokenize(source)?;
    let ast = parser::parse(tokens)?;
    check::check_program(&ast)
}

/// Compiles Tril source code through Place-based TCIM-MIR.
pub fn compile_to_mir(source: &str) -> Result<MirProgram, CompileError> {
    let typed = check(source)?;
    Ok(lower::lower_program(&typed))
}

/// Compiles Tril source code to readable BTVM TASM assembly text.
pub fn compile_to_tasm(source: &str) -> Result<String, CompileError> {
    let mir = compile_to_mir(source)?;
    Ok(codegen::emit_tasm(&mir))
}

/// Compiles Tril source code to an executable in-memory TEF program image.
pub fn compile_to_tef(source: &str) -> Result<TefProgram, CompileError> {
    let tasm = compile_to_tasm(source)?;
    btvm::assembler::assemble(&tasm).map_err(|err| {
        CompileError::new(
            span::Span::default(),
            format!("internal assembler error: {err}\n--- emitted TASM ---\n{tasm}"),
        )
    })
}

/// Compiles Tril source code to serialized TEF binary bytes.
pub fn compile_to_tef_bytes(source: &str) -> Result<Vec<u8>, CompileError> {
    let program = compile_to_tef(source)?;
    program
        .to_bytes()
        .map_err(|err| CompileError::new(span::Span::default(), format!("TEF encode error: {err}")))
}
