//! Position-independent `.dyna` runtime dynamic shared library linker (Phase 2B).

use std::collections::{HashMap, HashSet, VecDeque};

use btvm::core::{H, Trit, encode_balanced_i64};
use btvm::dyna::{DynaExport, DynaHook, DynaImage, DynaReloc, DynaRelocKind, DynaSegment};
use btvm::memory::Permissions;
use btvm::pkg_meta::PackageMeta;

use crate::tlib::{
    LinkUnit, RelocKind, RelocTarget, SectionKind, TlibError, merge_live_dyna_tables,
};

const SEG_GAP_TRITS: i64 = 4_096;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct SecRef {
    unit: usize,
    sec: u32,
}

#[derive(Clone, Copy)]
struct ExportLoc {
    unit: usize,
    sec: u32,
    offset: i64,
    abi_fingerprint: i64,
}

fn patch_trit_field(
    buf: &mut [Trit],
    sec_name: &str,
    off: i64,
    width: usize,
    val: i128,
) -> Result<(), TlibError> {
    let bound = if width == 27 {
        i128::from(H)
    } else {
        i128::from(btvm::core::Width::W9.half_bound())
    };
    if !(-bound..=bound).contains(&val) {
        return Err(TlibError::RelocOverflow {
            section: sec_name.to_string(),
            offset: off,
            value: val,
        });
    }
    let trits = encode_balanced_i64(val as i64, width).map_err(|_| TlibError::RelocOverflow {
        section: sec_name.to_string(),
        offset: off,
        value: val,
    })?;
    let start = off as usize;
    buf[start..start + width].copy_from_slice(&trits);
    Ok(())
}

/// Statically links `LinkUnit`s into a relocatable `DynaImage` ready for `SYS_DYNA_OPEN`.
pub fn link_to_dyna(
    units: &[LinkUnit],
    init_symbol: Option<&str>,
    fini_symbol: Option<&str>,
) -> Result<DynaImage, TlibError> {
    link_to_dyna_with_exports(units, None, init_symbol, fini_symbol)
}

/// Like `link_to_dyna`, optionally restricting exported symbols (and GC roots) to `exported_names`.
pub fn link_to_dyna_with_exports(
    units: &[LinkUnit],
    exported_names: Option<&[String]>,
    init_symbol: Option<&str>,
    fini_symbol: Option<&str>,
) -> Result<DynaImage, TlibError> {
    link_to_dyna_with_meta(units, exported_names, init_symbol, fini_symbol, None)
}

/// Like `link_to_dyna_with_exports`, attaching `PackageMeta` and finalizing its SHA-256 content hash.
pub fn link_to_dyna_with_meta(
    units: &[LinkUnit],
    exported_names: Option<&[String]>,
    init_symbol: Option<&str>,
    fini_symbol: Option<&str>,
    meta: Option<PackageMeta>,
) -> Result<DynaImage, TlibError> {
    let mut exports: HashMap<String, ExportLoc> = HashMap::new();
    let mut export_order: Vec<String> = Vec::new();
    for (uidx, unit) in units.iter().enumerate() {
        for exp in &unit.archive.exports {
            if exp.section as usize >= unit.archive.sections.len() {
                return Err(TlibError::InvalidFormat(format!(
                    "export '{}' references out-of-range section {}",
                    exp.name, exp.section
                )));
            }
            if exports.contains_key(&exp.name) {
                return Err(TlibError::DuplicateSymbol(exp.name.clone()));
            }
            exports.insert(
                exp.name.clone(),
                ExportLoc {
                    unit: uidx,
                    sec: exp.section,
                    offset: exp.offset,
                    abi_fingerprint: exp.abi_fingerprint,
                },
            );
            export_order.push(exp.name.clone());
        }
    }

    let public_export_names: Vec<String> = match exported_names {
        Some(list) => list.to_vec(),
        None => export_order
            .into_iter()
            .filter(|name| {
                Some(name.as_str()) != init_symbol
                    && Some(name.as_str()) != fini_symbol
                    && !name.starts_with("__tlib_init_")
            })
            .collect(),
    };

    let mut relocs_by_sec: HashMap<SecRef, Vec<usize>> = HashMap::new();
    for (uidx, unit) in units.iter().enumerate() {
        for (ridx, rel) in unit.archive.relocs.iter().enumerate() {
            relocs_by_sec
                .entry(SecRef {
                    unit: uidx,
                    sec: rel.section,
                })
                .or_default()
                .push(ridx);
        }
    }

    let mut live_set: HashSet<SecRef> = HashSet::new();
    let mut live_order: Vec<SecRef> = Vec::new();
    let mut queue: VecDeque<SecRef> = VecDeque::new();

    for name in public_export_names
        .iter()
        .map(String::as_str)
        .chain(init_symbol)
        .chain(fini_symbol)
    {
        let loc = *exports
            .get(name)
            .ok_or_else(|| TlibError::UndefinedSymbol(name.to_string()))?;
        let sref = SecRef {
            unit: loc.unit,
            sec: loc.sec,
        };
        if live_set.insert(sref) {
            live_order.push(sref);
            queue.push_back(sref);
        }
    }

    if live_order.is_empty() {
        return Err(TlibError::InvalidFormat(
            ".dyna image has no exported symbols".into(),
        ));
    }

    while let Some(sref) = queue.pop_front() {
        let Some(rel_indices) = relocs_by_sec.get(&sref) else {
            continue;
        };
        let archive = &units[sref.unit].archive;
        for &ridx in rel_indices {
            let rel = &archive.relocs[ridx];
            let target_ref = match rel.target {
                RelocTarget::Section(s) => SecRef {
                    unit: sref.unit,
                    sec: s,
                },
                RelocTarget::Export(e) => {
                    let exp = archive.exports.get(e as usize).ok_or_else(|| {
                        TlibError::InvalidFormat("reloc export index out of range".into())
                    })?;
                    SecRef {
                        unit: sref.unit,
                        sec: exp.section,
                    }
                }
                RelocTarget::Import(i) => {
                    let imp = archive.imports.get(i as usize).ok_or_else(|| {
                        TlibError::InvalidFormat("reloc import index out of range".into())
                    })?;
                    let prov = exports
                        .get(&imp.name)
                        .ok_or_else(|| TlibError::UndefinedSymbol(imp.name.clone()))?;
                    if imp.abi_fingerprint != 0
                        && prov.abi_fingerprint != 0
                        && imp.abi_fingerprint != prov.abi_fingerprint
                    {
                        return Err(TlibError::AbiMismatch {
                            symbol: imp.name.clone(),
                            expected: imp.abi_fingerprint,
                            actual: prov.abi_fingerprint,
                        });
                    }
                    SecRef {
                        unit: prov.unit,
                        sec: prov.sec,
                    }
                }
            };
            if live_set.insert(target_ref) {
                live_order.push(target_ref);
                queue.push_back(target_ref);
            }
        }
    }

    let mut code_secs = Vec::new();
    let mut ro_secs = Vec::new();
    let mut data_secs = Vec::new();
    let mut bss_secs = Vec::new();
    for &sref in &live_order {
        match units[sref.unit].archive.sections[sref.sec as usize].kind {
            SectionKind::Code => code_secs.push(sref),
            SectionKind::RoData => ro_secs.push(sref),
            SectionKind::Data => data_secs.push(sref),
            SectionKind::Bss => bss_secs.push(sref),
        }
    }
    if code_secs.is_empty() {
        return Err(TlibError::InvalidFormat(
            ".dyna image has no executable code segment".into(),
        ));
    }

    let mut sec_loc: HashMap<SecRef, (u32, i64)> = HashMap::new();
    let mut dyna_segments = Vec::new();

    let mut cursor = 0i64;
    let code_seg_idx = 0u32;
    let mut code_mem = 0i64;
    for &sref in &code_secs {
        sec_loc.insert(sref, (code_seg_idx, cursor));
        let sz = units[sref.unit].archive.sections[sref.sec as usize].memory_size;
        cursor = cursor
            .checked_add(sz)
            .ok_or(TlibError::AddressSpaceOverflow)?;
        code_mem += sz;
    }

    let mut ro_group_start = 0i64;
    let mut ro_mem = 0i64;
    let mut ro_seg_idx = None;
    if !ro_secs.is_empty() {
        cursor = cursor
            .checked_add(SEG_GAP_TRITS)
            .ok_or(TlibError::AddressSpaceOverflow)?;
        ro_group_start = cursor;
        let idx = 1u32;
        ro_seg_idx = Some(idx);
        for &sref in &ro_secs {
            sec_loc.insert(sref, (idx, cursor));
            let sz = units[sref.unit].archive.sections[sref.sec as usize].memory_size;
            cursor = cursor
                .checked_add(sz)
                .ok_or(TlibError::AddressSpaceOverflow)?;
            ro_mem += sz;
        }
    }

    let mut rw_group_start = 0i64;
    let mut rw_mem = 0i64;
    let mut rw_seg_idx = None;
    let rw_secs: Vec<SecRef> = data_secs.iter().chain(bss_secs.iter()).copied().collect();
    if !rw_secs.is_empty() {
        cursor = cursor
            .checked_add(SEG_GAP_TRITS)
            .ok_or(TlibError::AddressSpaceOverflow)?;
        rw_group_start = cursor;
        let idx = if ro_seg_idx.is_some() { 2u32 } else { 1u32 };
        rw_seg_idx = Some(idx);
        for &sref in &rw_secs {
            sec_loc.insert(sref, (idx, cursor));
            let sz = units[sref.unit].archive.sections[sref.sec as usize].memory_size;
            cursor = cursor
                .checked_add(sz)
                .ok_or(TlibError::AddressSpaceOverflow)?;
            rw_mem += sz;
        }
    }
    if cursor > H {
        return Err(TlibError::AddressSpaceOverflow);
    }

    let mut dyna_relocs = Vec::new();
    let code_data = build_dyna_seg_data(
        units,
        &code_secs,
        0,
        code_seg_idx,
        false,
        &sec_loc,
        &exports,
        &mut dyna_relocs,
    )?;
    dyna_segments.push(DynaSegment {
        rel_addr: 0,
        memory_size: code_mem,
        perms: Permissions {
            read: true,
            write: false,
            exec: true,
        },
        data: code_data,
    });

    if let Some(r_idx) = ro_seg_idx {
        let ro_data = build_dyna_seg_data(
            units,
            &ro_secs,
            ro_group_start,
            r_idx,
            false,
            &sec_loc,
            &exports,
            &mut dyna_relocs,
        )?;
        dyna_segments.push(DynaSegment {
            rel_addr: ro_group_start,
            memory_size: ro_mem,
            perms: Permissions {
                read: true,
                write: false,
                exec: false,
            },
            data: ro_data,
        });
    }

    if let Some(w_idx) = rw_seg_idx {
        let rw_data = build_dyna_seg_data(
            units,
            &rw_secs,
            rw_group_start,
            w_idx,
            !bss_secs.is_empty(),
            &sec_loc,
            &exports,
            &mut dyna_relocs,
        )?;
        dyna_segments.push(DynaSegment {
            rel_addr: rw_group_start,
            memory_size: rw_mem,
            perms: Permissions {
                read: true,
                write: true,
                exec: false,
            },
            data: rw_data,
        });
    }

    let mut dyna_exports = Vec::with_capacity(public_export_names.len());
    for name in public_export_names {
        let loc = exports[&name];
        let (seg_idx, sec_rel) = sec_loc[&SecRef {
            unit: loc.unit,
            sec: loc.sec,
        }];
        let seg_rel_addr = dyna_segments[seg_idx as usize].rel_addr;
        dyna_exports.push(DynaExport {
            name,
            seg_idx,
            offset: (sec_rel - seg_rel_addr) + loc.offset,
            abi_fingerprint: loc.abi_fingerprint,
        });
    }

    let resolve_hook = |sym_opt: Option<&str>| -> Option<DynaHook> {
        let sym = sym_opt?;
        let loc = exports.get(sym)?;
        let (seg_idx, sec_rel) = sec_loc[&SecRef {
            unit: loc.unit,
            sec: loc.sec,
        }];
        let seg_rel_addr = dyna_segments[seg_idx as usize].rel_addr;
        Some(DynaHook {
            seg_idx,
            offset: (sec_rel - seg_rel_addr) + loc.offset,
        })
    };

    let init = resolve_hook(init_symbol);
    let fini = resolve_hook(fini_symbol);

    let live_units: HashSet<usize> = live_order.iter().map(|s| s.unit).collect();
    let (dyna_needs, dyna_imports) = merge_live_dyna_tables(units, &live_units, |uidx, sec| {
        if units[uidx].archive.sections.get(sec as usize)?.kind != SectionKind::Data {
            return None;
        }
        let &(seg_idx, sec_rel) = sec_loc.get(&SecRef { unit: uidx, sec })?;
        let seg_rel_addr = dyna_segments[seg_idx as usize].rel_addr;
        Some((seg_idx, sec_rel - seg_rel_addr))
    })?;
    let effective_meta = meta.unwrap_or_else(|| {
        units
            .first()
            .map(|u| u.archive.meta.clone())
            .unwrap_or_else(PackageMeta::default_unnamed)
    });

    let mut image = DynaImage {
        meta: effective_meta,
        segments: dyna_segments,
        exports: dyna_exports,
        relocs: dyna_relocs,
        stubs: Vec::new(),
        init,
        fini,
        dyna_needs,
        dyna_imports,
    };
    image
        .validate()
        .map_err(|e| TlibError::InvalidFormat(format!("dyna validation failed: {e}")))?;
    image
        .finalize_hash()
        .map_err(|e| TlibError::InvalidFormat(format!("dyna hash finalization failed: {e}")))?;
    Ok(image)
}

#[allow(clippy::too_many_arguments)]
fn build_dyna_seg_data(
    units: &[LinkUnit],
    secs: &[SecRef],
    group_rel_start: i64,
    dyna_seg_idx: u32,
    pad_last_to_mem: bool,
    sec_loc: &HashMap<SecRef, (u32, i64)>,
    exports: &HashMap<String, ExportLoc>,
    out_relocs: &mut Vec<DynaReloc>,
) -> Result<Vec<Trit>, TlibError> {
    let mut buf = Vec::new();
    let mut min_keep_len = 0usize;
    for (pos, &sref) in secs.iter().enumerate() {
        let sec = &units[sref.unit].archive.sections[sref.sec as usize];
        let local_start = buf.len();
        buf.extend_from_slice(&sec.data);
        let pad_to_mem = pad_last_to_mem || pos + 1 < secs.len();
        if pad_to_mem && (sec.data.len() as i64) < sec.memory_size {
            buf.resize(local_start + sec.memory_size as usize, 0);
        }

        let sec_rel_addr = sec_loc[&sref].1;
        let archive = &units[sref.unit].archive;
        for rel in archive.relocs.iter().filter(|r| r.section == sref.sec) {
            let target_rel_base = match rel.target {
                RelocTarget::Section(ts) => {
                    sec_loc[&SecRef {
                        unit: sref.unit,
                        sec: ts,
                    }]
                        .1
                }
                RelocTarget::Export(e) => {
                    let exp = &archive.exports[e as usize];
                    sec_loc[&SecRef {
                        unit: sref.unit,
                        sec: exp.section,
                    }]
                        .1
                        + exp.offset
                }
                RelocTarget::Import(i) => {
                    let imp = &archive.imports[i as usize];
                    let prov = exports[&imp.name];
                    sec_loc[&SecRef {
                        unit: prov.unit,
                        sec: prov.sec,
                    }]
                        .1
                        + prov.offset
                }
            };
            let target_rel_addr = i128::from(target_rel_base) + i128::from(rel.addend);
            let width = match rel.kind {
                RelocKind::Abs27 | RelocKind::Rel27 => 27usize,
                RelocKind::Abs9 | RelocKind::Rel9 => 9usize,
            };
            if (rel.offset as usize) + width > sec.data.len() {
                return Err(TlibError::InvalidFormat(format!(
                    "reloc at {} in section '{}' extends past initialized data",
                    rel.offset, sec.name
                )));
            }
            let site_rel_addr = i128::from(sec_rel_addr) + i128::from(rel.offset);
            let patch_val = match rel.kind {
                RelocKind::Rel27 | RelocKind::Rel9 => target_rel_addr - site_rel_addr,
                RelocKind::Abs27 | RelocKind::Abs9 => target_rel_addr,
            };
            patch_trit_field(
                &mut buf[local_start..],
                &sec.name,
                rel.offset,
                width,
                patch_val,
            )?;

            if matches!(rel.kind, RelocKind::Abs27 | RelocKind::Abs9) {
                let seg_off = (sec_rel_addr - group_rel_start) + rel.offset;
                let end_needed = (seg_off as usize) + width;
                if end_needed > min_keep_len {
                    min_keep_len = end_needed;
                }
                out_relocs.push(DynaReloc {
                    seg_idx: dyna_seg_idx,
                    offset: seg_off,
                    kind: match rel.kind {
                        RelocKind::Abs27 => DynaRelocKind::Abs27,
                        RelocKind::Abs9 => DynaRelocKind::Abs9,
                        _ => unreachable!(),
                    },
                    target_rel_addr: target_rel_addr as i64,
                });
            }
        }
    }

    while buf.len() > min_keep_len && buf.last() == Some(&0) {
        buf.pop();
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tlib::assemble_object;
    use btvm::host::MemoryHost;
    use btvm::vm::{ExecState, Vm};

    #[test]
    fn link_to_dyna_relocates_and_executes_via_syscalls() {
        let lib_src = r#"
.section init, rx
.export __dyna_init, 0
__dyna_init:
    FILL.27 [BIAS], 100, 1
    JMP [FP+0]

.section fn_add, rx
.export add_bias, 777
add_bias:
    ADD.27 [FP+54], [FP+81], [BIAS], 1
    JMP [FP+0]

.section rw_bias, rw
BIAS: .word 0
"#;
        let (lib_obj, _, _) = assemble_object(lib_src).unwrap();
        let dyna_img = link_to_dyna(
            &[LinkUnit {
                archive: lib_obj,
                labels: vec![],
                source_lines: vec![],
                vars: vec![],
            }],
            Some("__dyna_init"),
            None,
        )
        .unwrap();
        let dyna_bytes = dyna_img.to_bytes().unwrap();

        let host_src = r#"
.entry __start
.segment code, 0, rx
__start:
    FILL.27 [SYS], 18, 1
    FILL.27 [SYS+27], 0, 1
    FILL.27 [SYS+54], 8192, 1
    FILL.27 [SYS+81], 4, 1
    FILL.27 [SYS+108], 0, 1
    SYSCALL [SYS], [SYS]
    COPY [STACK], [SYS+27], 27
    FILL.27 [FP_PTR], 4096, 1
    ADD.27 [FP_PTR], [STACK], [FP_PTR], 1
    SETFP [[FP_PTR]]

    ; SYS_DYNA_OPEN(0, "plugin.dyna", 11, 0)
    FILL.27 [SYS], 27, 1
    FILL.27 [SYS+27], 0, 1
    FILL.27 [SYS+54], LIB_PATH, 1
    FILL.27 [SYS+81], 11, 1
    FILL.27 [SYS+108], 0, 1
    SYSCALL [SYS], [SYS]
    BR3 [SYS], err, open_ok, err
open_ok:
    COPY [HANDLE], [SYS+27], 27

    ; SYS_DYNA_SYM(handle, "add_bias", 8, 777)
    FILL.27 [SYS], 28, 1
    COPY [SYS+27], [HANDLE], 27
    FILL.27 [SYS+54], SYM_NAME, 1
    FILL.27 [SYS+81], 8, 1
    FILL.27 [SYS+108], 777, 1
    SYSCALL [SYS], [SYS]
    BR3 [SYS], err, sym_ok, err
sym_ok:
    COPY [FN_PTR], [SYS+27], 27

    ; Call add_bias(23) at child FP = FP - 108
    FILL.27 [FP-27], 23, 1
    GETFP [FP-81]
    SETFP [FP-108]
    JAL [FP+0], [FN_PTR]
    SETFP [[FP+27]]
    COPY [RES], [FP-54], 27

    ; SYS_DYNA_CLOSE(handle, 0)
    FILL.27 [SYS], 29, 1
    COPY [SYS+27], [HANDLE], 27
    FILL.27 [SYS+54], 0, 1
    SYSCALL [SYS], [SYS]
    BR3 [SYS], err, close_ok, err
close_ok:
    FILL.27 [SYS], 0, 1
    COPY [SYS+27], [RES], 27
    SYSCALL [SYS], [SYS]
err:
    FILL.27 [SYS], 0, 1
    FILL.27 [SYS+27], -1, 1
    SYSCALL [SYS], [SYS]

.segment ro, -4096, r
LIB_PATH: .utf8 "plugin.dyna"
SYM_NAME: .utf8 "add_bias"

.segment data, -8192, rw
SYS: .word 0
    .word 0
    .word 0
    .word 0
    .word 0
STACK: .word 0
FP_PTR: .word 0
HANDLE: .word 0
FN_PTR: .word 0
RES: .word 0
"#;
        let host_tef = crate::assemble(host_src).unwrap();
        let mut host = MemoryHost::new();
        host.mount_dyna("plugin.dyna", dyna_bytes);
        let mut vm = Vm::load_with_host(&host_tef, Box::new(host)).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(123));
    }
}
