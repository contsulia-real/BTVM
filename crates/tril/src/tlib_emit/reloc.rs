//! Relocatable TASM emitters for `.tlib` libraries, `.dyna` shared libraries, and `.tlib`/`.dyna`-linked executables.

use std::collections::BTreeMap;
use std::fmt::Write;

use btvm::core::Trit;

use crate::codegen::{Emitter, dyna_iat::DynaImportPlan};
use crate::mir::MirProgram;
use crate::tlib_abi::{RUNTIME_SYS_BLK_ABI, RUNTIME_WORD_ABI};

use super::LibExportPlan;

fn collect_extern_decls(
    mir: &MirProgram,
    extra_externs: &[(String, i64)],
) -> BTreeMap<String, i64> {
    let mut externs = BTreeMap::new();
    for f in &mir.funcs {
        if let Some(ext) = &f.extern_link
            && ext.dyna_dep.is_none()
        {
            externs.insert(ext.symbol.clone(), ext.abi_fingerprint);
        }
    }
    for g in &mir.globals {
        if let Some(ext) = &g.extern_link
            && ext.dyna_dep.is_none()
        {
            externs.insert(ext.symbol.clone(), ext.abi_fingerprint);
        }
    }
    for (sym, abi) in extra_externs {
        externs.insert(sym.clone(), *abi);
    }
    externs
}

fn emit_rodata_section(out: &mut String, emitter: &Emitter<'_>, mir: &MirProgram) {
    if emitter.ro_labels.is_empty() && mir.vtables.is_empty() {
        return;
    }
    writeln!(out, ".section rodata, r").unwrap();
    for (label, trits) in &emitter.ro_labels {
        let s: String = trits
            .iter()
            .map(|&t| match t {
                -1 => '-',
                0 => '0',
                1 => '+',
                _ => unreachable!(),
            })
            .collect();
        writeln!(out, "{label}: .trits \"{s}\"").unwrap();
    }
    for vt in &mir.vtables {
        writeln!(out, "{}:", vt.label).unwrap();
        for &fid in &vt.methods {
            writeln!(out, "    .word {}", emitter.func_label(fid)).unwrap();
        }
    }
}

pub(super) fn emit_reloc_tasm_for_lib(
    mir: &MirProgram,
    plan: &LibExportPlan,
    meta: Option<&btvm::pkg_meta::PackageMeta>,
) -> String {
    emit_reloc_tasm_for_lib_or_dyna(mir, plan, &[], false, meta, None, None)
}

pub(super) fn emit_reloc_tasm_for_dyna(
    mir: &MirProgram,
    plan: &LibExportPlan,
    tlib_init_hooks: &[(String, i64)],
    meta: Option<&btvm::pkg_meta::PackageMeta>,
    user_init_sym: Option<&str>,
    user_fini_sym: Option<&str>,
) -> (String, bool, bool) {
    let has_local_init =
        mir.funcs.iter().any(|f| f.symbol == "__init_globals") || user_init_sym.is_some();
    let needs_init = !tlib_init_hooks.is_empty() || has_local_init;
    let needs_fini = user_fini_sym.is_some();
    let text = emit_reloc_tasm_for_lib_or_dyna(
        mir,
        plan,
        tlib_init_hooks,
        true,
        meta,
        user_init_sym,
        user_fini_sym,
    );
    (text, needs_init, needs_fini)
}

fn emit_hook_call(code: &mut String, func: &crate::mir::MirFunc) {
    let child_off = func.io_size;
    writeln!(code, "    GETFP [FP-{}]", child_off - 27).unwrap();
    writeln!(code, "    SETFP [FP-{child_off}]").unwrap();
    writeln!(code, "    JAL [FP+0], __fn_{}", func.symbol).unwrap();
    writeln!(code, "    SETFP [[FP+27]]").unwrap();
}

fn emit_reloc_tasm_for_lib_or_dyna(
    mir: &MirProgram,
    plan: &LibExportPlan,
    tlib_init_hooks: &[(String, i64)],
    is_dyna: bool,
    meta: Option<&btvm::pkg_meta::PackageMeta>,
    user_init_sym: Option<&str>,
    user_fini_sym: Option<&str>,
) -> String {
    let dyna_plan = DynaImportPlan::from_mir(mir);
    let mut emitter = Emitter::new(mir);
    let mut emitted_funcs = Vec::new();
    for (idx, func) in mir.funcs.iter().enumerate() {
        if func.extern_link.is_some() {
            continue;
        }
        emitter.emit_func(func);
        let code = emitter.take_code();
        emitted_funcs.push((idx, func, code));
    }

    let mut init_code = String::new();
    let mut fini_code = String::new();
    if is_dyna {
        let local_init = mir.funcs.iter().find(|f| f.symbol == "__init_globals");
        let user_init = user_init_sym.and_then(|s| mir.funcs.iter().find(|f| f.symbol == s));
        if !tlib_init_hooks.is_empty() || local_init.is_some() || user_init.is_some() {
            for (hook_sym, _) in tlib_init_hooks {
                writeln!(emitter.code, "    GETFP [FP-27]").unwrap();
                writeln!(emitter.code, "    SETFP [FP-54]").unwrap();
                writeln!(emitter.code, "    JAL [FP+0], {hook_sym}").unwrap();
                writeln!(emitter.code, "    SETFP [[FP+27]]").unwrap();
            }
            if let Some(init_fn) = local_init {
                emit_hook_call(&mut emitter.code, init_fn);
            }
            if let Some(user_fn) = user_init {
                emit_hook_call(&mut emitter.code, user_fn);
            }
            writeln!(emitter.code, "    JMP [FP+0]").unwrap();
            init_code = emitter.take_code();
        }
        if let Some(fini_fn) = user_fini_sym.and_then(|s| mir.funcs.iter().find(|f| f.symbol == s))
        {
            emit_hook_call(&mut emitter.code, fini_fn);
            writeln!(emitter.code, "    JMP [FP+0]").unwrap();
            fini_code = emitter.take_code();
        }
    }

    let mut externs = collect_extern_decls(mir, tlib_init_hooks);
    let uses_sys_blk = emitted_funcs
        .iter()
        .any(|(_, _, c)| c.contains("__sys_blk"));
    let uses_root_fp = emitted_funcs
        .iter()
        .any(|(_, _, c)| c.contains("__root_fp"));
    let uses_stack_base = emitted_funcs
        .iter()
        .any(|(_, _, c)| c.contains("__stack_base"));
    if !is_dyna {
        if uses_sys_blk {
            externs.insert("__sys_blk".to_string(), RUNTIME_SYS_BLK_ABI);
        }
        if uses_root_fp {
            externs.insert("__root_fp".to_string(), RUNTIME_WORD_ABI);
        }
        if uses_stack_base {
            externs.insert("__stack_base".to_string(), RUNTIME_WORD_ABI);
        }
    }

    let mut out = String::new();
    if let Some(m) = meta {
        crate::codegen::dyna_iat::format_meta_line(&mut out, m);
    }
    dyna_plan.emit_directives(&mut out);
    for (sym, abi) in &externs {
        writeln!(out, ".extern {sym}, {abi}").unwrap();
    }

    for (idx, func, code) in emitted_funcs {
        writeln!(out, ".section fn_{idx}, rx").unwrap();
        let internal_label = format!("__fn_{}", func.symbol);
        if let Some(exp) = plan.func_exports.get(&func.symbol) {
            writeln!(out, ".export {}, {}", exp.export_name, exp.abi_fingerprint).unwrap();
            if exp.export_name != internal_label {
                writeln!(out, "{}:", exp.export_name).unwrap();
            }
        }
        if func.symbol == "__init_globals"
            && let Some((hook_name, hook_abi)) = &plan.init_hook
        {
            writeln!(out, ".export {hook_name}, {hook_abi}").unwrap();
            writeln!(out, "{hook_name}:").unwrap();
        }
        out.push_str(&code);
    }

    if !dyna_plan.is_empty() {
        writeln!(out, ".section dyna_plt, rx").unwrap();
        dyna_plan.emit_plt_thunks(&mut out);
    }
    if !init_code.is_empty() {
        writeln!(out, ".section dyna_init, rx").unwrap();
        writeln!(out, ".export __dyna_init, 0").unwrap();
        writeln!(out, "__dyna_init:").unwrap();
        out.push_str(&init_code);
    }
    if !fini_code.is_empty() {
        writeln!(out, ".section dyna_fini, rx").unwrap();
        writeln!(out, ".export __dyna_fini_hook, 0").unwrap();
        writeln!(out, "__dyna_fini_hook:").unwrap();
        out.push_str(&fini_code);
    }

    emit_rodata_section(&mut out, &emitter, mir);

    for (idx, g) in mir.globals.iter().enumerate() {
        if g.extern_link.is_some() {
            continue;
        }
        writeln!(out, ".section data_{idx}, rw").unwrap();
        let local_label = format!("__g_{idx}_{}", g.name);
        if let Some(exp) = plan.global_exports.get(&idx) {
            writeln!(out, ".export {}, {}", exp.export_name, exp.abi_fingerprint).unwrap();
            if exp.export_name != local_label {
                writeln!(out, "{}:", exp.export_name).unwrap();
            }
        }
        let w = mir.types.width_trits(g.ty);
        writeln!(out, "{local_label}: .reserve {w}").unwrap();
    }

    if !dyna_plan.is_empty() {
        writeln!(out, ".section dyna_iat, rw").unwrap();
        dyna_plan.emit_data_slots(&mut out);
    }

    if is_dyna && (uses_sys_blk || uses_root_fp || uses_stack_base) {
        writeln!(out, ".section dyna_rt, rw").unwrap();
        if uses_sys_blk {
            writeln!(out, "__sys_blk: .word 0").unwrap();
            writeln!(out, ".word 0\n.word 0\n.word 0\n.word 0").unwrap();
        }
        if uses_stack_base {
            writeln!(out, "__stack_base: .word 0").unwrap();
        }
        if uses_root_fp {
            writeln!(out, "__root_fp: .word 0").unwrap();
        }
    }

    let _ = Trit::default();
    out
}

pub(super) fn emit_reloc_tasm_for_bin(
    mir: &MirProgram,
    tlib_init_hooks: &[(String, i64)],
    meta: Option<&btvm::pkg_meta::PackageMeta>,
) -> String {
    let externs = collect_extern_decls(mir, tlib_init_hooks);
    let dyna_plan = DynaImportPlan::from_mir(mir);
    let mut emitter = Emitter::new(mir);
    let hook_names: Vec<String> = tlib_init_hooks.iter().map(|(s, _)| s.clone()).collect();
    emitter.emit_crt0_with_plan(&hook_names, &dyna_plan);
    let entry_code = emitter.take_code();

    let mut emitted_funcs = Vec::new();
    for (idx, func) in mir.funcs.iter().enumerate() {
        if func.extern_link.is_some() {
            continue;
        }
        emitter.emit_func(func);
        let code = emitter.take_code();
        emitted_funcs.push((idx, code));
    }

    let mut out = String::new();
    if let Some(m) = meta {
        crate::codegen::dyna_iat::format_meta_line(&mut out, m);
    }
    dyna_plan.emit_directives(&mut out);
    for (sym, abi) in &externs {
        writeln!(out, ".extern {sym}, {abi}").unwrap();
    }

    writeln!(out, ".section entry, rx").unwrap();
    writeln!(out, ".export __start, 0").unwrap();
    out.push_str(&entry_code);

    for (idx, code) in emitted_funcs {
        writeln!(out, ".section fn_{idx}, rx").unwrap();
        out.push_str(&code);
    }

    if !dyna_plan.is_empty() {
        writeln!(out, ".section dyna_plt, rx").unwrap();
        dyna_plan.emit_plt_thunks(&mut out);
    }

    emit_rodata_section(&mut out, &emitter, mir);

    writeln!(out, ".section data, rw").unwrap();
    writeln!(out, ".export __sys_blk, {RUNTIME_SYS_BLK_ABI}").unwrap();
    writeln!(out, "__sys_blk: .word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".export __stack_base, {RUNTIME_WORD_ABI}").unwrap();
    writeln!(out, "__stack_base: .word 0").unwrap();
    writeln!(out, ".export __root_fp, {RUNTIME_WORD_ABI}").unwrap();
    writeln!(out, "__root_fp: .word 0").unwrap();
    dyna_plan.emit_data_slots(&mut out);
    for (i, g) in mir.globals.iter().enumerate() {
        if g.extern_link.is_none() {
            let w = mir.types.width_trits(g.ty);
            writeln!(out, "__g_{i}_{}: .reserve {w}", g.name).unwrap();
        }
    }

    out
}
