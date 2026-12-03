//! Native TEF/DYNA v2 dynamic import plan generator.
//!
//! Emits declarative `.dyna_need` / `.dyna_import` metadata tables alongside RW IAT/GOT pointer
//! slots and `JMP [__iat_f_<id>]` PLT thunks. `btvm` resolves, maps, and patches every slot before
//! instruction `0` executes.

use std::collections::HashMap;
use std::fmt::Write;

use btvm::pkg_meta::ContentHash;

use crate::ast::DynaDepRef;
use crate::mir::MirProgram;

#[derive(Clone, Debug)]
struct DynaFuncImport {
    need_idx: u32,
    symbol: String,
    abi_fingerprint: i64,
    plt_label: String,
    slot_label: String,
}

#[derive(Clone, Debug)]
struct DynaGlobalImport {
    need_idx: u32,
    symbol: String,
    abi_fingerprint: i64,
    slot_label: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct DynaImportPlan {
    needs: Vec<DynaDepRef>,
    funcs: Vec<DynaFuncImport>,
    globals: Vec<DynaGlobalImport>,
}

fn push_escaped(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            _ => out.push(ch),
        }
    }
    out.push('"');
}

pub(crate) fn format_meta_line(out: &mut String, meta: &btvm::pkg_meta::PackageMeta) {
    out.push_str(".meta ");
    push_escaped(out, &meta.name);
    out.push_str(", ");
    push_escaped(out, &meta.version.to_string());
    if !meta.content_hash.is_zero() {
        out.push_str(", ");
        push_escaped(out, &meta.content_hash.to_hex());
    }
    out.push('\n');
}

impl DynaImportPlan {
    pub fn from_mir(mir: &MirProgram) -> Self {
        let mut plan = Self::default();
        let mut need_indices: HashMap<(String, String, [u8; 32]), u32> = HashMap::new();
        let mut intern_need = |dep: &DynaDepRef| -> u32 {
            let name = if dep.name.is_empty() {
                "app".to_string()
            } else {
                dep.name.clone()
            };
            let version_req = if dep.version_req.is_empty() {
                "*".to_string()
            } else {
                dep.version_req.clone()
            };
            let key = (name.clone(), version_req.clone(), dep.preferred_hash.0);
            if let Some(&idx) = need_indices.get(&key) {
                return idx;
            }
            let idx = plan.needs.len() as u32;
            need_indices.insert(key, idx);
            plan.needs.push(DynaDepRef {
                name,
                version_req,
                preferred_hash: dep.preferred_hash,
            });
            idx
        };

        for (fid, func) in mir.funcs.iter().enumerate() {
            if let Some(ext) = &func.extern_link
                && let Some(dep) = &ext.dyna_dep
            {
                let need_idx = intern_need(dep);
                plan.funcs.push(DynaFuncImport {
                    need_idx,
                    symbol: ext.symbol.clone(),
                    abi_fingerprint: ext.abi_fingerprint,
                    plt_label: format!("__plt_f_{fid}"),
                    slot_label: format!("__iat_f_{fid}"),
                });
            }
        }

        for (gid, g) in mir.globals.iter().enumerate() {
            if let Some(ext) = &g.extern_link
                && let Some(dep) = &ext.dyna_dep
            {
                let need_idx = intern_need(dep);
                plan.globals.push(DynaGlobalImport {
                    need_idx,
                    symbol: ext.symbol.clone(),
                    abi_fingerprint: ext.abi_fingerprint,
                    slot_label: format!("__got_g_{gid}"),
                });
            }
        }

        plan
    }

    pub fn is_empty(&self) -> bool {
        self.funcs.is_empty() && self.globals.is_empty()
    }

    pub fn total_data_words(&self) -> usize {
        self.funcs.len() + self.globals.len()
    }

    pub fn emit_directives(&self, out: &mut String) {
        for need in &self.needs {
            out.push_str(".dyna_need ");
            push_escaped(out, &need.name);
            out.push_str(", ");
            push_escaped(out, &need.version_req);
            if need.preferred_hash != ContentHash::ZERO {
                out.push_str(", ");
                push_escaped(out, &need.preferred_hash.to_hex());
            }
            out.push('\n');
        }
        for func in &self.funcs {
            let _ = write!(out, ".dyna_import {}, ", func.need_idx);
            push_escaped(out, &func.symbol);
            let _ = writeln!(out, ", {}, {}", func.abi_fingerprint, func.slot_label);
        }
        for glob in &self.globals {
            let _ = write!(out, ".dyna_import {}, ", glob.need_idx);
            push_escaped(out, &glob.symbol);
            let _ = writeln!(out, ", {}, {}", glob.abi_fingerprint, glob.slot_label);
        }
    }

    pub fn emit_plt_thunks(&self, out: &mut String) {
        for func in &self.funcs {
            let _ = writeln!(out, "{}:", func.plt_label);
            let _ = writeln!(out, "    JMP [{}]", func.slot_label);
        }
    }

    pub fn emit_data_slots(&self, out: &mut String) {
        for func in &self.funcs {
            let _ = writeln!(out, "{}:", func.slot_label);
            let _ = writeln!(out, "    .word 0");
        }
        for glob in &self.globals {
            let _ = writeln!(out, "{}:", glob.slot_label);
            let _ = writeln!(out, "    .word 0");
        }
    }
}
