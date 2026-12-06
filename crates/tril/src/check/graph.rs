//! Submodule extracted from check.rs.

use super::*;

mod pass0;
mod pass1;
use pass0::{pass0a_step, pass0b_enum_step, pass0b_struct_step};
use pass1::pass1_step;

pub fn check_loaded_graph(graph: &LoadedGraph) -> Result<TypedProgram, CompileError> {
    check_loaded_graph_with_kind(graph, CompileKind::Bin)
}

pub fn check_loaded_graph_with_kind(
    graph: &LoadedGraph,
    kind: CompileKind,
) -> Result<TypedProgram, CompileError> {
    let mut scopes: Vec<ModScope> = graph
        .modules
        .iter()
        .map(|m| ModScope {
            mod_id: m.id.0,
            ..ModScope::default()
        })
        .collect();
    let builtin_concrete = builtin_concrete_ifaces();
    let builtin_generic = builtin_generic_ifaces();
    let mut checker = Checker::new();
    checker.module_sources = graph
        .modules
        .iter()
        .map(|m| (m.file_path.clone(), m.source.clone()))
        .collect();
    for (expected_idx, iface) in builtin_concrete.iter().enumerate() {
        let id = checker.new_iface(graph.entry_id, iface, SubstEnv::empty(), iface.name.clone());
        debug_assert_eq!(id.0, expected_idx);
    }
    for iface in &builtin_generic {
        checker.generic_ifaces.push((graph.entry_id, iface));
    }

    for scope in &mut scopes {
        scope.visible_types.insert(
            "Error".into(),
            Binding::Unique(Type::Struct(checker.types.error_struct)),
        );
        scope.visible_types.insert(
            "Range".into(),
            Binding::Unique(Type::Struct(checker.types.range_struct)),
        );
        scope.visible_types.insert(
            "RangeInclusive".into(),
            Binding::Unique(Type::Struct(checker.types.range_incl_struct)),
        );
    }
    // Pass 0a: Register composite type names & generic type templates per module in topological order,
    // and populate type & submodule imports (`use` / `pub use`).
    let mut struct_decls: Vec<(StructId, ModuleId, &StructDecl)> = Vec::new();
    let mut enum_decls: Vec<(EnumId, ModuleId, &EnumDecl)> = Vec::new();

    for &mid in &graph.topo_order {
        pass0a_step(
            mid,
            graph,
            &mut scopes,
            &mut checker,
            &mut struct_decls,
            &mut enum_decls,
        )
        .map_err(|e| checker.attach_mod_err(mid, e))?;
    }

    for module in &graph.modules {
        validate_decl_bounds(&module.program, module.id, &scopes, &mut checker)
            .map_err(|e| checker.attach_mod_err(module.id, e))?;
    }
    validate_super_iface_cycles(&scopes, &checker)?;
    validate_type_alias_cycles(&scopes, &checker)?;
    for index in 0..checker.iface_decls.len() {
        let iface_mod = checker.iface_decls[index].0;
        checker
            .populate_iface(IfaceId(index), &scopes, 0)
            .map_err(|e| checker.attach_mod_err(iface_mod, e))?;
    }

    const MAX_REPORTED_ERRORS: usize = 20;

    // Pass 0b: Resolve field types inside non-generic structs & enums using each defining module's scope.
    let mut pass0b_errors: Vec<CompileError> = Vec::new();
    for &(sid, mid, decl) in &struct_decls {
        if pass0b_errors.len() >= MAX_REPORTED_ERRORS {
            break;
        }
        if let Err(e) = pass0b_struct_step(sid, mid, decl, &scopes, &mut checker) {
            pass0b_errors.push(checker.attach_mod_err(mid, e));
        }
    }

    for &(eid, mid, decl) in &enum_decls {
        if pass0b_errors.len() >= MAX_REPORTED_ERRORS {
            break;
        }
        if let Err(e) = pass0b_enum_step(eid, mid, decl, &scopes, &mut checker) {
            pass0b_errors.push(checker.attach_mod_err(mid, e));
        }
    }
    if !pass0b_errors.is_empty() {
        let first = pass0b_errors.remove(0);
        return Err(first.with_related(pass0b_errors));
    }

    // Pass 0c: DFS value-containment cycle check & exact Trit layout computation.
    checker.finalize_pending_layouts()?;

    for &mid in &graph.topo_order {
        checker
            .register_impl_declarations(
                mid,
                &graph.modules[mid.0].program.items,
                &struct_decls,
                &enum_decls,
                &scopes,
            )
            .map_err(|e| checker.attach_mod_err(mid, e))?;
    }

    // Pass 1 (in topological order):
    // Import functions/extensions/globals, register concrete & generic functions/extensions,
    // and check & register globals in dependency order.
    let mut pending_top_funcs: Vec<PendingTopFunc<'_>> = Vec::new();
    let mut pending_methods: Vec<PendingMethod<'_>> = Vec::new();

    for &mid in &graph.topo_order {
        pass1_step(
            mid,
            graph,
            &struct_decls,
            &mut scopes,
            &mut checker,
            &mut pending_top_funcs,
            &mut pending_methods,
        )
        .map_err(|e| checker.attach_mod_err(mid, e))?;
    }

    // Verify `main` entrypoint ONLY in `graph.entry_id` when compiling a binary target.
    let entry_scope = &scopes[graph.entry_id.0];
    let main_id = match kind {
        CompileKind::Bin => {
            if entry_scope.own_generic_funcs.contains_key("main") {
                return Err(checker.attach_mod_err(
                    graph.entry_id,
                    CompileError::new(
                        Span::default(),
                        "entrypoint `main` cannot declare generic parameters",
                    ),
                ));
            }
            let main_sig = entry_scope
                .own_funcs
                .get("main")
                .map(|(s, _)| s.clone())
                .ok_or_else(|| {
                    checker.attach_mod_err(
                        graph.entry_id,
                        CompileError::new(
                            Span::default(),
                            "missing entrypoint `func main() -> i27`",
                        ),
                    )
                })?;
            if !main_sig.params.is_empty()
                || (main_sig.return_type != Type::I27
                    && !matches!(main_sig.return_type, Type::Enum(id) if checker.types.result_types(id) == Some((Type::I27,Type::Struct(checker.types.error_struct)))))
            {
                return Err(checker.attach_mod_err(
                    graph.entry_id,
                    CompileError::new(
                        Span::default(),
                        "entrypoint must have signature `func main() -> i27` or `func main() -> Result<i27, Error>`",
                    ),
                ));
            }
            main_sig.id
        }
        CompileKind::Lib | CompileKind::Dyna => FuncId(0),
    };

    // Pass 2: Check all concrete methods & top functions module-by-module in topological order,
    // then drain the monomorphization worklist until empty.
    let mut errors: Vec<CompileError> = Vec::new();
    for &mid in &graph.topo_order {
        for pm in pending_methods.iter().filter(|pm| pm.mod_id == mid) {
            if errors.len() >= MAX_REPORTED_ERRORS {
                break;
            }
            if let Err(e) = checker.check_func_body(
                &scopes[pm.mod_id.0],
                &scopes,
                pm.id,
                &pm.sig,
                pm.decl,
                &[],
                SubstEnv::empty(),
                0,
            ) {
                errors.push(e);
            }
        }
        for pf in pending_top_funcs.iter().filter(|pf| pf.mod_id == mid) {
            if errors.len() >= MAX_REPORTED_ERRORS {
                break;
            }
            if let Err(e) = checker.check_func_body(
                &scopes[pf.mod_id.0],
                &scopes,
                pf.id,
                &pf.sig,
                pf.decl,
                &[],
                SubstEnv::empty(),
                0,
            ) {
                errors.push(e);
            }
        }
    }
    while errors.len() < MAX_REPORTED_ERRORS {
        if let Err(e) = checker.check_pending_impls(&scopes) {
            errors.push(e);
            break;
        }
        let Some(job) = checker.mono_worklist.pop_front() else {
            break;
        };
        if let Err(e) = checker.check_pending_mono_body(&scopes[job.mod_id.0], &scopes, job) {
            errors.push(e);
        }
    }

    if !errors.is_empty() {
        let first = errors.remove(0);
        return Err(first.with_related(errors));
    }

    let funcs: Vec<TypedFunc> = checker
        .funcs
        .into_iter()
        .map(|opt| opt.expect("every declared function checked"))
        .collect();

    verify_global_borrow_exclusivity(
        &funcs,
        &checker.globals,
        &checker.types,
        checker.global_view_checks,
    )?;

    Ok(TypedProgram {
        types: checker.types,
        globals: checker.globals,
        funcs,
        main_id,
        is_lib: kind != CompileKind::Bin,
    })
}
