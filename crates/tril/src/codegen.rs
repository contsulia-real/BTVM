//! Emits readable BTVM TASM assembly from Place-based TCIM-MIR (P3-A2).

use std::collections::BTreeMap;
use std::fmt::Write;

use btvm::btf::DecodedFloat;
use btvm::core::{H, Trit};

use crate::btf_lit::encode_btf_trits;
use crate::mir::*;
use crate::types::Type;

mod crt0;
pub(crate) mod dyna_iat;
mod ops;
mod stmt;

const GUARD_TRITS: i64 = 4_096;
const MAIN_STACK_TRITS: i64 = 262_144;
const TOTAL_STACK_TRITS: i64 = GUARD_TRITS + MAIN_STACK_TRITS;
const SEG_GAP_TRITS: i64 = 4_096;

/// Reserved per-function codegen scratch slots placed directly below `func.locals_trits`:
/// `t_rel(1T)`, `t_ord(1T)`, `t_w27(27T)`, `t_const(27T)`, `t_addr0..4(5 * 27T)`, `t_loop(27T)`.
const CODEGEN_SCRATCH_TRITS: i64 = 218;

pub fn emit_tasm(mir: &MirProgram) -> String {
    emit_tasm_with_meta(mir, None)
}

pub fn emit_tasm_with_meta(mir: &MirProgram, meta: Option<&btvm::pkg_meta::PackageMeta>) -> String {
    let dyna_plan = dyna_iat::DynaImportPlan::from_mir(mir);
    let mut emitter = Emitter::new(mir);

    emitter.emit_crt0_with_plan(&[], &dyna_plan);
    for func in &mir.funcs {
        if func.extern_link.is_none() {
            emitter.emit_func(func);
        }
    }
    dyna_plan.emit_plt_thunks(&mut emitter.code);

    let ro_trits_len: i64 = emitter
        .ro_labels
        .iter()
        .map(|(_, trits)| i64::try_from(trits.len()).unwrap())
        .sum();
    let vtable_trits_len: i64 = mir
        .vtables
        .iter()
        .map(|vt| i64::try_from(vt.methods.len() * 27).unwrap())
        .sum();
    let ro_size_trits = ro_trits_len + vtable_trits_len;
    let globals_size_trits: i64 = mir
        .globals
        .iter()
        .filter(|g| g.extern_link.is_none())
        .map(|g| i64::from(mir.types.width_trits(g.ty)))
        .sum();
    let data_size_trits = 7 * 27 + (dyna_plan.total_data_words() as i64) * 27 + globals_size_trits;

    // Place `.ro` and `.data` dynamically in negative memory below `.segment code` (which starts at 0)
    // with `SEG_GAP_TRITS` separation so arbitrarily large static globals never overlap code/ro.
    let ro_base = -(ro_size_trits + SEG_GAP_TRITS);
    let data_top = if ro_size_trits > 0 {
        ro_base - SEG_GAP_TRITS
    } else {
        -SEG_GAP_TRITS
    };
    let data_base = data_top - data_size_trits;
    assert!(
        data_base > -H,
        "static ro and data segments exceed BTVM 27T negative address space"
    );

    let mut out = String::new();
    if let Some(meta) = meta {
        dyna_iat::format_meta_line(&mut out, meta);
    }
    dyna_plan.emit_directives(&mut out);
    writeln!(out, ".entry 0").unwrap();
    writeln!(out, ".segment code, 0, rx").unwrap();
    out.push_str(&emitter.code);

    if !emitter.ro_labels.is_empty() || !mir.vtables.is_empty() {
        writeln!(out, ".segment ro, {ro_base}, r").unwrap();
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

    writeln!(out, ".segment data, {data_base}, rw").unwrap();
    writeln!(out, "__sys_blk: .word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, "__stack_base: .word 0").unwrap();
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

pub(crate) struct Emitter<'a> {
    pub(crate) mir: &'a MirProgram,
    pub(crate) code: String,
    pub(crate) ro_floats: BTreeMap<Vec<Trit>, String>,
    pub(crate) ro_strings: BTreeMap<Vec<u8>, String>,
    pub(crate) ro_labels: Vec<(String, Vec<Trit>)>,
    pub(crate) label_counter: usize,
}

impl<'a> Emitter<'a> {
    pub(crate) fn new(mir: &'a MirProgram) -> Self {
        Self {
            mir,
            code: String::new(),
            ro_floats: BTreeMap::new(),
            ro_strings: BTreeMap::new(),
            ro_labels: Vec::new(),
            label_counter: 0,
        }
    }

    pub(crate) fn take_code(&mut self) -> String {
        std::mem::take(&mut self.code)
    }

    pub(crate) fn func_label(&self, fid: crate::hir::FuncId) -> String {
        let f = &self.mir.funcs[fid.0];
        if let Some(ext) = &f.extern_link {
            if ext.dyna_dep.is_some() {
                format!("__plt_f_{}", fid.0)
            } else {
                ext.symbol.clone()
            }
        } else {
            format!("__fn_{}", f.symbol)
        }
    }

    pub(crate) fn global_label(&self, idx: usize) -> String {
        let g = &self.mir.globals[idx];
        if let Some(ext) = &g.extern_link {
            ext.symbol.clone()
        } else {
            format!("__g_{idx}_{}", g.name)
        }
    }
    pub(crate) fn next_label(&mut self, prefix: &str) -> String {
        let id = self.label_counter;
        self.label_counter += 1;
        format!("__L_{prefix}_{id}")
    }

    fn intern_float(&mut self, val: DecodedFloat, ty: Type) -> String {
        let format = ty.float_format().expect("float type");
        let trits = encode_btf_trits(val, format);
        if let Some(existing) = self.ro_floats.get(&trits) {
            return existing.clone();
        }
        let label = format!("__ro_f_{}", self.ro_labels.len());
        self.ro_floats.insert(trits.clone(), label.clone());
        self.ro_labels.push((label.clone(), trits));
        label
    }

    pub(crate) fn intern_string(&mut self, bytes: &[u8]) -> String {
        if let Some(label) = self.ro_strings.get(bytes) {
            return label.clone();
        }
        let label = format!("__ro_s_{}", self.ro_strings.len());
        let mut trits = vec![0; bytes.len() * 9];
        for (byte, tryte) in bytes.iter().zip(trits.as_chunks_mut::<9>().0) {
            btvm::core::encode_balanced_into(i128::from(*byte), tryte).expect("byte fits in 9T");
        }
        self.ro_labels.push((label.clone(), trits));
        self.ro_strings.insert(bytes.to_vec(), label.clone());
        label
    }
}

fn fp_offset(offset: i64) -> String {
    if offset == 0 {
        "[FP+0]".to_string()
    } else if offset > 0 {
        format!("[FP+{offset}]")
    } else {
        format!("[FP{offset}]")
    }
}
