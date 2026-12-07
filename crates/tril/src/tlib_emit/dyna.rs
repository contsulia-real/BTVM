//! `.dyna` shared library compilation from a checked Tril package graph.

use std::collections::{HashMap, HashSet};

use btvm::dyna::{DynaImage, DynaStub, DynaStubKind};
use btvm::pkg_meta::{ContentHash, PackageMeta, SemVer};
use tasm::dyna::link_to_dyna_with_meta;
use tasm::tlib::{LinkUnit, StubKind, assemble_object};

use crate::ast::TopItem;
use crate::check::{CompileKind, check_loaded_graph_with_kind};
use crate::diag::CompileError;
use crate::hir::FuncId;
use crate::lower::lower_program;
use crate::module::{LoadedGraph, ModuleId};
use crate::opt::optimize_program_with_roots;
use crate::span::Span;
use crate::tlib_abi::{global_abi_fingerprint, mir_func_abi_fingerprint};

use super::reloc::emit_reloc_tasm_for_dyna;
use super::stub::build_stubs_with_mode;
use super::{FuncExportSpec, GlobalExportSpec, LibExportPlan, collect_exported_ast_spans};

pub fn compile_graph_to_dyna(
    graph: &LoadedGraph,
    pkg_name: &str,
) -> Result<DynaImage, CompileError> {
    compile_graph_to_dyna_with_meta(
        graph,
        PackageMeta::new(pkg_name, SemVer::ZERO_ONE_ZERO, ContentHash::ZERO),
    )
}

pub fn compile_graph_to_dyna_with_meta(
    graph: &LoadedGraph,
    meta: PackageMeta,
) -> Result<DynaImage, CompileError> {
    let entry_mod = &graph.modules[graph.entry_id.0];
    let mut entry_free_spans: HashMap<Span, String> = HashMap::new();
    let mut user_init_span: Option<Span> = None;
    let mut user_fini_span: Option<Span> = None;
    let mut seen_free_names = HashSet::new();
    for item in &entry_mod.program.items {
        if let TopItem::Func(f) = item
            && f.generics.is_empty()
            && f.receiver.is_none()
        {
            if f.name == "__dyna_init" || f.name == "__dyna_fini" {
                if !f.params.is_empty() {
                    return Err(CompileError::new(
                        f.span,
                        format!(
                            ".dyna lifecycle hook '{}' must take zero parameters",
                            f.name
                        ),
                    )
                    .with_source(&entry_mod.file_path, &entry_mod.source));
                }
                if f.name == "__dyna_init" {
                    user_init_span = Some(f.span);
                } else {
                    user_fini_span = Some(f.span);
                }
                continue;
            }
            if f.is_pub {
                if !seen_free_names.insert(f.name.clone()) {
                    return Err(CompileError::new(
                        f.span,
                        format!("duplicate exported function '{}' in .dyna library", f.name),
                    )
                    .with_source(&entry_mod.file_path, &entry_mod.source));
                }
                entry_free_spans.insert(f.span, f.name.clone());
            }
        }
    }

    let hir = check_loaded_graph_with_kind(graph, CompileKind::Dyna)?;
    let (fn_spans, global_spans) = collect_exported_ast_spans(graph);

    let mut export_roots: Vec<FuncId> = Vec::new();
    let mut user_init_mir_sym: Option<String> = None;
    let mut user_fini_mir_sym: Option<String> = None;
    let mut export_fn_info: Vec<(ModuleId, Span, String, String)> = Vec::new();
    for tf in &hir.funcs {
        if tf.extern_link.is_none() && tf.mod_id == Some(graph.entry_id) {
            if Some(tf.span) == user_init_span {
                export_roots.push(tf.id);
                user_init_mir_sym = Some(tf.symbol.clone());
                continue;
            }
            if Some(tf.span) == user_fini_span {
                export_roots.push(tf.id);
                user_fini_mir_sym = Some(tf.symbol.clone());
                continue;
            }
        }
        if tf.extern_link.is_none()
            && let Some(mid) = tf.mod_id
            && fn_spans.contains(&(mid, tf.span))
        {
            let export_name = if mid == graph.entry_id
                && let Some(clean) = entry_free_spans.get(&tf.span)
            {
                clean.clone()
            } else {
                tf.symbol.clone()
            };
            export_roots.push(tf.id);
            export_fn_info.push((mid, tf.span, tf.symbol.clone(), export_name));
        }
    }

    let mut export_global_info: Vec<(ModuleId, Span, usize)> = Vec::new();
    for (idx, tg) in hir.globals.iter().enumerate() {
        if tg.extern_link.is_none()
            && let Some(mid) = tg.mod_id
            && global_spans.contains(&(mid, tg.span))
        {
            export_global_info.push((mid, tg.span, idx));
        }
    }

    if export_fn_info.is_empty() && export_global_info.is_empty() {
        return Err(CompileError::new(
            Span::default(),
            ".dyna library must export at least one public function, method, or binding",
        )
        .with_source(&entry_mod.file_path, &entry_mod.source));
    }

    let mut mir = lower_program(&hir);
    if let Some(init_fn) = mir.funcs.iter().find(|f| f.symbol == "__init_globals") {
        export_roots.push(init_fn.id);
    }
    optimize_program_with_roots(&mut mir, &export_roots);

    let mut func_exports = HashMap::new();
    let mut func_by_span = HashMap::new();
    let mut exported_names = Vec::new();
    for (mid, span, mir_sym, export_name) in export_fn_info {
        let Some(mfunc) = mir.funcs.iter().find(|f| f.symbol == mir_sym) else {
            continue;
        };
        let abi_fp = mir_func_abi_fingerprint(&mir.types, mfunc);
        func_by_span.insert((mid, span), (export_name.clone(), abi_fp));
        exported_names.push(export_name.clone());
        func_exports.insert(
            mir_sym,
            FuncExportSpec {
                export_name,
                abi_fingerprint: abi_fp,
            },
        );
    }

    let mut global_exports = HashMap::new();
    let mut global_by_span = HashMap::new();
    for (mid, span, g_idx) in export_global_info {
        let g = &mir.globals[g_idx];
        let abi_fp = global_abi_fingerprint(&mir.types, g.ty);
        let export_name = format!("__g_{g_idx}_{}", g.name);
        global_by_span.insert((mid, span), (export_name.clone(), abi_fp));
        exported_names.push(export_name.clone());
        global_exports.insert(
            g_idx,
            GlobalExportSpec {
                export_name,
                abi_fingerprint: abi_fp,
            },
        );
    }

    let mut tlib_hooks = Vec::new();
    let mut seen_hooks = HashSet::new();
    for archive in &graph.tlib_archives {
        for exp in &archive.exports {
            if exp.name.starts_with("__tlib_init_") && seen_hooks.insert(exp.name.clone()) {
                tlib_hooks.push((exp.name.clone(), exp.abi_fingerprint));
            }
        }
    }

    let plan = LibExportPlan {
        func_exports,
        global_exports,
        init_hook: None,
    };
    let (reloc_tasm, needs_init, needs_fini) = emit_reloc_tasm_for_dyna(
        &mir,
        &plan,
        &tlib_hooks,
        Some(&meta),
        user_init_mir_sym.as_deref(),
        user_fini_mir_sym.as_deref(),
    );
    let init_symbol = needs_init.then_some("__dyna_init");
    let fini_symbol = needs_fini.then_some("__dyna_fini_hook");

    let (root_archive, labels, source_lines) = assemble_object(&reloc_tasm).map_err(|err| {
        CompileError::new(
            Span::default(),
            format!(
                "internal assembler error for .dyna: {err}\n--- emitted TASM ---\n{reloc_tasm}"
            ),
        )
    })?;
    let mut units = Vec::with_capacity(1 + graph.tlib_archives.len());
    units.push(LinkUnit {
        archive: root_archive,
        labels,
        source_lines,
        vars: Vec::new(),
    });
    for archive in &graph.tlib_archives {
        units.push(LinkUnit {
            archive: (**archive).clone(),
            labels: Vec::new(),
            source_lines: Vec::new(),
            vars: Vec::new(),
        });
    }

    let mut image = link_to_dyna_with_meta(
        &units,
        Some(&exported_names),
        init_symbol,
        fini_symbol,
        Some(meta),
    )
    .map_err(|err| CompileError::new(Span::default(), format!(".dyna link error: {err}")))?;
    let raw_stubs = build_stubs_with_mode(graph, &plan, &func_by_span, &global_by_span, true);
    image.stubs = raw_stubs
        .into_iter()
        .map(|s| DynaStub {
            module_path: s.module_path,
            kind: match s.kind {
                StubKind::InterfaceHeader => DynaStubKind::InterfaceHeader,
                StubKind::GenericTemplate => DynaStubKind::GenericTemplate,
            },
            content: s.content,
        })
        .collect();
    image
        .finalize_hash()
        .map_err(|err| CompileError::new(Span::default(), format!(".dyna hash error: {err}")))?;
    Ok(image)
}
