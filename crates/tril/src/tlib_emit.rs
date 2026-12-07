//! `.tlib` compilation and static-linking orchestration for Tril.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use btvm::pkg_meta::{ContentHash, PackageMeta, SemVer};
use btvm::tef::TefProgram;
use tasm::tlib::{
    LinkUnit, TlibArchive, assemble_object, assemble_object_with_vars, link_to_tef_with_meta,
};

use crate::ast::TopItem;
use crate::check::{CompileKind, check_loaded_graph_with_kind};
use crate::diag::CompileError;
use crate::hir::FuncId;
use crate::lower::lower_program;
use crate::mir::MirProgram;
use crate::module::{LoadedGraph, ModuleId};
use crate::opt::optimize_program_with_roots;
use crate::span::Span;
use crate::tlib_abi::{
    INIT_HOOK_ABI, compute_lib_tag, global_abi_fingerprint, mir_func_abi_fingerprint,
};

mod dyna;
mod reloc;
mod stub;

pub use dyna::{compile_graph_to_dyna, compile_graph_to_dyna_with_meta};
use reloc::{emit_reloc_tasm_for_bin, emit_reloc_tasm_for_lib};
use stub::{build_tlib_stubs, collect_module_stub_deps};

pub(crate) struct FuncExportSpec {
    pub export_name: String,
    pub abi_fingerprint: i64,
}

pub(crate) struct GlobalExportSpec {
    pub export_name: String,
    pub abi_fingerprint: i64,
}

pub(crate) struct LibExportPlan {
    pub func_exports: HashMap<String, FuncExportSpec>,
    pub global_exports: HashMap<usize, GlobalExportSpec>,
    pub init_hook: Option<(String, i64)>,
}

type SpanSet = HashSet<(ModuleId, Span)>;

pub(super) fn collect_exported_ast_spans(graph: &LoadedGraph) -> (SpanSet, SpanSet) {
    let root_pkg = graph.modules[graph.entry_id.0].pkg_id;
    let mut fn_spans = HashSet::new();
    let mut global_spans = HashSet::new();
    for lmod in &graph.modules {
        if lmod.pkg_id != root_pkg {
            continue;
        }
        let stub_deps = collect_module_stub_deps(lmod);
        for item in &lmod.program.items {
            match item {
                TopItem::Struct(s)
                    if s.generics.is_empty()
                        && (s.is_pub || stub_deps.needed_types.contains(&s.name)) =>
                {
                    for m in &s.methods {
                        if m.generics.is_empty()
                            && ((s.is_pub
                                && (m.is_pub || m.name == "drop" || !s.implements.is_empty()))
                                || stub_deps.needed_priv_fns.contains(&m.span))
                        {
                            fn_spans.insert((lmod.id, m.span));
                        }
                    }
                }
                TopItem::Extend(ext) if ext.is_pub && ext.generics.is_empty() => {
                    for m in &ext.methods {
                        if m.generics.is_empty() {
                            fn_spans.insert((lmod.id, m.span));
                        }
                    }
                }
                TopItem::Func(f)
                    if f.generics.is_empty()
                        && (f.is_pub || stub_deps.needed_priv_fns.contains(&f.span)) =>
                {
                    fn_spans.insert((lmod.id, f.span));
                }
                TopItem::Binding(b)
                    if b.is_pub || stub_deps.needed_priv_globals.contains(&b.span) =>
                {
                    global_spans.insert((lmod.id, b.span));
                }
                _ => {}
            }
        }
    }
    (fn_spans, global_spans)
}

pub fn compile_graph_to_tlib(
    graph: &LoadedGraph,
    pkg_name: &str,
) -> Result<TlibArchive, CompileError> {
    compile_graph_to_tlib_with_meta(
        graph,
        PackageMeta::new(pkg_name, SemVer::ZERO_ONE_ZERO, ContentHash::ZERO),
    )
}

pub fn compile_graph_to_tlib_with_meta(
    graph: &LoadedGraph,
    meta: PackageMeta,
) -> Result<TlibArchive, CompileError> {
    let hir = check_loaded_graph_with_kind(graph, CompileKind::Lib)?;
    let (fn_spans, global_spans) = collect_exported_ast_spans(graph);

    let mut export_roots: Vec<FuncId> = Vec::new();
    let mut export_fn_info: Vec<(ModuleId, Span, String)> = Vec::new();
    for tf in &hir.funcs {
        if tf.extern_link.is_none()
            && let Some(mid) = tf.mod_id
            && fn_spans.contains(&(mid, tf.span))
        {
            export_roots.push(tf.id);
            export_fn_info.push((mid, tf.span, tf.symbol.clone()));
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

    let mut mir = lower_program(&hir);
    if let Some(init_fn) = mir.funcs.iter().find(|f| f.symbol == "__init_globals") {
        export_roots.push(init_fn.id);
    }
    optimize_program_with_roots(&mut mir, &export_roots);

    let mut seed = String::new();
    for (_, _, sym) in &export_fn_info {
        writeln!(seed, "fn:{sym}").unwrap();
    }
    for (_, _, idx) in &export_global_info {
        writeln!(seed, "gl:{idx}:{}", mir.globals[*idx].name).unwrap();
    }
    let tag = compute_lib_tag(&meta.name, &seed);

    let mut func_exports = HashMap::new();
    let mut func_by_span = HashMap::new();
    for (mid, span, mir_sym) in export_fn_info {
        let Some(mfunc) = mir.funcs.iter().find(|f| f.symbol == mir_sym) else {
            continue;
        };
        let abi_fp = mir_func_abi_fingerprint(&mir.types, mfunc);
        let export_name = format!("__tlib_{tag}__fn_{mir_sym}");
        func_by_span.insert((mid, span), (export_name.clone(), abi_fp));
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
        let export_name = format!("__tlib_{tag}__g_{g_idx}_{}", g.name);
        global_by_span.insert((mid, span), (export_name.clone(), abi_fp));
        global_exports.insert(
            g_idx,
            GlobalExportSpec {
                export_name,
                abi_fingerprint: abi_fp,
            },
        );
    }

    let init_hook = mir
        .funcs
        .iter()
        .any(|f| f.symbol == "__init_globals")
        .then(|| (format!("__tlib_init_{tag}"), INIT_HOOK_ABI));

    let plan = LibExportPlan {
        func_exports,
        global_exports,
        init_hook,
    };

    let reloc_tasm = emit_reloc_tasm_for_lib(&mir, &plan, Some(&meta));
    let (mut archive, _, _) = assemble_object(&reloc_tasm).map_err(|err| {
        CompileError::new(
            Span::default(),
            format!("internal relocatable assembler error for .tlib: {err}\n--- emitted TASM ---\n{reloc_tasm}"),
        )
    })?;
    archive.meta = meta;
    archive.stubs = build_tlib_stubs(graph, &plan, &func_by_span, &global_by_span);
    archive
        .finalize_hash()
        .map_err(|err| CompileError::new(Span::default(), format!(".tlib hash error: {err}")))?;
    Ok(archive)
}

pub fn compile_graph_to_tef_via_linker(
    graph: &LoadedGraph,
    mir: &MirProgram,
) -> Result<(TefProgram, String), CompileError> {
    compile_graph_to_tef_via_linker_with_meta(graph, mir, None)
}

pub fn compile_graph_to_tef_via_linker_with_meta(
    graph: &LoadedGraph,
    mir: &MirProgram,
    meta: Option<&PackageMeta>,
) -> Result<(TefProgram, String), CompileError> {
    let mut tlib_init_hooks = Vec::new();
    let mut seen_hooks = HashSet::new();
    for archive in &graph.tlib_archives {
        for exp in &archive.exports {
            if exp.name.starts_with("__tlib_init_") && seen_hooks.insert(exp.name.clone()) {
                tlib_init_hooks.push((exp.name.clone(), exp.abi_fingerprint));
            }
        }
    }

    let reloc_tasm = emit_reloc_tasm_for_bin(mir, &tlib_init_hooks, meta);
    let (bin_archive, labels, source_lines, vars) =
        assemble_object_with_vars(&reloc_tasm).map_err(|err| {
        CompileError::new(
            Span::default(),
            format!(
                "internal relocatable assembler error: {err}\n--- emitted TASM ---\n{reloc_tasm}"
            ),
        )
    })?;

    let mut units = Vec::with_capacity(1 + graph.tlib_archives.len());
    units.push(LinkUnit {
        archive: bin_archive,
        labels,
        source_lines,
        vars,
    });
    for archive in &graph.tlib_archives {
        units.push(LinkUnit {
            archive: (**archive).clone(),
            labels: Vec::new(),
            source_lines: Vec::new(),
            vars: Vec::new(),
        });
    }

    link_to_tef_with_meta(&units, "__start", meta.cloned()).map_err(|err| {
        CompileError::new(Span::default(), format!(".tlib static link error: {err}"))
    })
}
