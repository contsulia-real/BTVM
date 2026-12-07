use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write;

use btvm::core::{H, Trit, encode_balanced_i64};
use btvm::memory::Permissions;
use btvm::pkg_meta::{DynaImport, DynaNeed, PackageMeta};
use btvm::tef::{TefProgram, TefSegment};

use super::object::{DebugVar, ExecLabel, SourceLineEntry};
use super::{RelocKind, RelocTarget, SectionKind, TlibArchive, TlibError};

const SEG_GAP_TRITS: i64 = 4_096;

/// Input unit to the `.tlib` static linker: a relocatable archive plus optional local symbol map info.
#[derive(Clone, Debug)]
pub struct LinkUnit {
    pub archive: TlibArchive,
    pub labels: Vec<ExecLabel>,
    pub source_lines: Vec<SourceLineEntry>,
    pub vars: Vec<DebugVar>,
}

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

fn patch_field(
    buf: &mut [Trit],
    sec_name: &str,
    reloc_off: i64,
    kind: RelocKind,
    val: i128,
) -> Result<(), TlibError> {
    let width = match kind {
        RelocKind::Abs27 | RelocKind::Rel27 => 27usize,
        RelocKind::Abs9 | RelocKind::Rel9 => 9usize,
    };
    let bound = match kind {
        RelocKind::Abs27 | RelocKind::Rel27 => i128::from(H),
        RelocKind::Abs9 | RelocKind::Rel9 => i128::from(btvm::core::Width::W9.half_bound()),
    };
    if !(-bound..=bound).contains(&val) {
        return Err(TlibError::RelocOverflow {
            section: sec_name.to_string(),
            offset: reloc_off,
            value: val,
        });
    }
    let trits = encode_balanced_i64(val as i64, width).map_err(|_| TlibError::RelocOverflow {
        section: sec_name.to_string(),
        offset: reloc_off,
        value: val,
    })?;
    let start = reloc_off as usize;
    buf[start..start + width].copy_from_slice(&trits);
    Ok(())
}

pub(crate) fn merge_live_dyna_tables(
    units: &[LinkUnit],
    live_units: &HashSet<usize>,
    mut slot_location: impl FnMut(usize, u32) -> Option<(u32, i64)>,
) -> Result<(Vec<DynaNeed>, Vec<DynaImport>), TlibError> {
    let mut dyna_needs: Vec<DynaNeed> = Vec::new();
    let mut need_map: HashMap<(String, String, [u8; 32]), u32> = HashMap::new();
    let mut intern_need = |need: &DynaNeed| -> u32 {
        let key = (
            need.name.clone(),
            need.version_req.clone(),
            need.preferred_hash.0,
        );
        if let Some(&idx) = need_map.get(&key) {
            return idx;
        }
        let idx = dyna_needs.len() as u32;
        need_map.insert(key, idx);
        dyna_needs.push(need.clone());
        idx
    };

    let mut dyna_imports: Vec<DynaImport> = Vec::new();
    for (uidx, unit) in units.iter().enumerate() {
        let mut referenced = vec![false; unit.archive.dyna_needs.len()];
        for imp in &unit.archive.dyna_imports {
            let Some(flag) = referenced.get_mut(imp.need_idx as usize) else {
                return Err(TlibError::InvalidFormat(format!(
                    "dyna_import '{}' references out-of-range need_idx {}",
                    imp.symbol, imp.need_idx
                )));
            };
            *flag = true;
            let Some((slot_seg_idx, sec_off)) = slot_location(uidx, imp.section) else {
                continue;
            };
            let sec = unit
                .archive
                .sections
                .get(imp.section as usize)
                .ok_or_else(|| {
                    TlibError::InvalidFormat(format!(
                        "dyna_import '{}' references out-of-range section {}",
                        imp.symbol, imp.section
                    ))
                })?;
            if sec.kind != SectionKind::Data {
                return Err(TlibError::InvalidFormat(format!(
                    "dyna_import '{}' slot section '{}' must be RW data",
                    imp.symbol, sec.name
                )));
            }
            let merged_idx = intern_need(&unit.archive.dyna_needs[imp.need_idx as usize]);
            dyna_imports.push(DynaImport {
                need_idx: merged_idx,
                symbol: imp.symbol.clone(),
                abi_fingerprint: imp.abi_fingerprint,
                slot_seg_idx,
                slot_offset: sec_off + imp.offset,
            });
        }
        if live_units.contains(&uidx) {
            for (nidx, used_by_import) in referenced.into_iter().enumerate() {
                if !used_by_import {
                    intern_need(&unit.archive.dyna_needs[nidx]);
                }
            }
        }
    }

    Ok((dyna_needs, dyna_imports))
}

/// Statically links one or more `LinkUnit`s starting from `entry_symbol`:
/// runs GC-sections, validates 27T ABI fingerprints, merges sections into TEF (v1 or v2),
/// patches all relocations, and produces `# BTVM symbol map v1`.
pub fn link_to_tef(
    units: &[LinkUnit],
    entry_symbol: &str,
) -> Result<(TefProgram, String), TlibError> {
    link_to_tef_with_meta(units, entry_symbol, None)
}

/// Like `link_to_tef`, attaching optional `PackageMeta` (producing TEF v2 when metadata or dynamic
/// library tables are present).
pub fn link_to_tef_with_meta(
    units: &[LinkUnit],
    entry_symbol: &str,
    meta: Option<PackageMeta>,
) -> Result<(TefProgram, String), TlibError> {
    let mut exports: HashMap<String, ExportLoc> = HashMap::new();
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
        }
    }

    let entry_loc = *exports
        .get(entry_symbol)
        .ok_or_else(|| TlibError::UndefinedSymbol(entry_symbol.to_string()))?;
    if units[entry_loc.unit].archive.sections[entry_loc.sec as usize].kind != SectionKind::Code {
        return Err(TlibError::InvalidFormat(format!(
            "entry symbol '{entry_symbol}' is not in an executable section"
        )));
    }

    // 1. Pre-index relocs per section for O(1) BFS traversal.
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

    // 2. GC-sections from entry section.
    let entry_ref = SecRef {
        unit: entry_loc.unit,
        sec: entry_loc.sec,
    };
    let mut live_set: HashSet<SecRef> = HashSet::new();
    let mut live_order: Vec<SecRef> = Vec::new();
    let mut queue: VecDeque<SecRef> = VecDeque::new();
    live_set.insert(entry_ref);
    live_order.push(entry_ref);
    queue.push_back(entry_ref);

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

    // 3. Partition live sections into Code / RoData / Data / Bss (keep entry_ref first in Code).
    let mut code_secs = Vec::new();
    let mut ro_secs = Vec::new();
    let mut data_secs = Vec::new();
    let mut bss_secs = Vec::new();
    for &sref in &live_order {
        let kind = units[sref.unit].archive.sections[sref.sec as usize].kind;
        match kind {
            SectionKind::Code => code_secs.push(sref),
            SectionKind::RoData => ro_secs.push(sref),
            SectionKind::Data => data_secs.push(sref),
            SectionKind::Bss => bss_secs.push(sref),
        }
    }

    let mut sec_bases: HashMap<SecRef, i64> = HashMap::new();
    let mut code_cursor = 0i64;
    for &sref in &code_secs {
        sec_bases.insert(sref, code_cursor);
        let size = units[sref.unit].archive.sections[sref.sec as usize].memory_size;
        code_cursor = code_cursor
            .checked_add(size)
            .ok_or(TlibError::AddressSpaceOverflow)?;
    }

    let ro_total: i128 = ro_secs
        .iter()
        .map(|s| i128::from(units[s.unit].archive.sections[s.sec as usize].memory_size))
        .sum();
    let ro_base = if ro_total > 0 {
        let base_i128 = -(ro_total + i128::from(SEG_GAP_TRITS));
        i64::try_from(base_i128).map_err(|_| TlibError::AddressSpaceOverflow)?
    } else {
        0
    };
    let mut ro_cursor = ro_base;
    for &sref in &ro_secs {
        sec_bases.insert(sref, ro_cursor);
        ro_cursor += units[sref.unit].archive.sections[sref.sec as usize].memory_size;
    }

    let rw_total: i128 = data_secs
        .iter()
        .chain(bss_secs.iter())
        .map(|s| i128::from(units[s.unit].archive.sections[s.sec as usize].memory_size))
        .sum();
    let rw_top = if ro_total > 0 {
        i128::from(ro_base) - i128::from(SEG_GAP_TRITS)
    } else {
        -i128::from(SEG_GAP_TRITS)
    };
    let rw_base = if rw_total > 0 {
        let b = rw_top - rw_total;
        if b <= -i128::from(H) {
            return Err(TlibError::AddressSpaceOverflow);
        }
        b as i64
    } else {
        0
    };
    let mut rw_cursor = rw_base;
    for &sref in data_secs.iter().chain(bss_secs.iter()) {
        sec_bases.insert(sref, rw_cursor);
        rw_cursor += units[sref.unit].archive.sections[sref.sec as usize].memory_size;
    }

    if code_cursor > H {
        return Err(TlibError::AddressSpaceOverflow);
    }

    // 4. Assemble merged segment buffers and patch relocs.
    let mut code_buf = assemble_segment_data(units, &code_secs, false, &sec_bases, &exports)?;
    let mut ro_buf = assemble_segment_data(units, &ro_secs, false, &sec_bases, &exports)?;
    let mut rw_buf = assemble_segment_data(
        units,
        &data_secs,
        !bss_secs.is_empty(),
        &sec_bases,
        &exports,
    )?;

    // Trim any redundant trailing zeros on TEF segment data (TEF zero-fills up to memory_size).
    while code_buf.last() == Some(&0) {
        code_buf.pop();
    }
    while ro_buf.last() == Some(&0) {
        ro_buf.pop();
    }
    while rw_buf.last() == Some(&0) {
        rw_buf.pop();
    }

    let mut segments = Vec::new();
    segments.push(TefSegment {
        address: 0,
        memory_size: code_cursor,
        perms: Permissions {
            read: true,
            write: false,
            exec: true,
        },
        data: code_buf,
    });
    if ro_total > 0 {
        segments.push(TefSegment {
            address: ro_base,
            memory_size: ro_total as i64,
            perms: Permissions {
                read: true,
                write: false,
                exec: false,
            },
            data: ro_buf,
        });
    }
    let rw_seg_idx = if ro_total > 0 { 2u32 } else { 1u32 };
    if rw_total > 0 {
        segments.push(TefSegment {
            address: rw_base,
            memory_size: rw_total as i64,
            perms: Permissions {
                read: true,
                write: true,
                exec: false,
            },
            data: rw_buf,
        });
    }

    let live_units: HashSet<usize> = live_order.iter().map(|s| s.unit).collect();
    let (dyna_needs, dyna_imports) = merge_live_dyna_tables(units, &live_units, |uidx, sec| {
        if units[uidx].archive.sections.get(sec as usize)?.kind != SectionKind::Data {
            return None;
        }
        let &sec_base = sec_bases.get(&SecRef { unit: uidx, sec })?;
        Some((rw_seg_idx, sec_base - rw_base))
    })?;
    let effective_meta = meta.or_else(|| {
        units
            .first()
            .map(|u| &u.archive.meta)
            .filter(|m| *m != &PackageMeta::default_unnamed())
            .cloned()
    });

    let entry = sec_bases[&entry_ref] + entry_loc.offset;
    let mut program = TefProgram {
        entry,
        segments,
        meta: effective_meta,
        permissions: Default::default(),
        dyna_needs,
        dyna_imports,
    };
    program.validate()?;
    if program.meta.is_some() {
        program.finalize_hash()?;
    }

    // 5. Build `# BTVM symbol map v1`.
    let mut map_labels: Vec<(i64, String)> = Vec::new();
    let mut map_lines: Vec<(i64, String, u32)> = Vec::new();
    let mut map_vars: Vec<(String, String, i64, i64, bool, String)> = Vec::new();
    for (uidx, unit) in units.iter().enumerate() {
        for &(sec, off, ref name) in &unit.labels {
            let sref = SecRef { unit: uidx, sec };
            if let Some(&base) = sec_bases.get(&sref) {
                map_labels.push((base + off, name.clone()));
            }
        }
        for exp in &unit.archive.exports {
            let sref = SecRef {
                unit: uidx,
                sec: exp.section,
            };
            if let Some(sec) = unit.archive.sections.get(exp.section as usize)
                && sec.kind == SectionKind::Code
                && let Some(&base) = sec_bases.get(&sref)
            {
                map_labels.push((base + exp.offset, exp.name.clone()));
            }
        }
        for &(sec, off, ref file, ln) in &unit.source_lines {
            let sref = SecRef { unit: uidx, sec };
            if let Some(&base) = sec_bases.get(&sref) {
                map_lines.push((base + off, file.clone(), ln));
            }
        }
        for v in &unit.vars {
            let sref = SecRef {
                unit: uidx,
                sec: v.section,
            };
            if sec_bases.contains_key(&sref) {
                map_vars.push((
                    v.func_label.clone(),
                    v.name.clone(),
                    v.fp_offset,
                    v.width_trits,
                    v.indirect,
                    v.type_name.clone(),
                ));
            }
        }
    }
    map_labels.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    map_labels.dedup();
    map_lines.sort_by_key(|a| a.0);
    map_lines.dedup_by_key(|(pc, _, _)| *pc);
    map_vars.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.1.cmp(&b.1))
    });
    map_vars.dedup();

    let mut map = String::from("# BTVM symbol map v1\n");
    for (pc, name) in map_labels {
        let _ = writeln!(map, "L {pc} {name}");
    }
    for (pc, file, ln) in map_lines {
        let _ = writeln!(map, "S {pc} {file}:{ln}");
    }
    for (func_label, name, fp_off, width, indirect, ty_name) in map_vars {
        let _ = writeln!(
            map,
            "V {func_label} {name} {fp_off} {width} {} {ty_name}",
            u8::from(indirect)
        );
    }
    Ok((program, map))
}

fn assemble_segment_data(
    units: &[LinkUnit],
    secs: &[SecRef],
    pad_last_to_mem: bool,
    sec_bases: &HashMap<SecRef, i64>,
    exports: &HashMap<String, ExportLoc>,
) -> Result<Vec<Trit>, TlibError> {
    let mut buf = Vec::new();
    for (pos, &sref) in secs.iter().enumerate() {
        let sec = &units[sref.unit].archive.sections[sref.sec as usize];
        let local_start = buf.len();
        buf.extend_from_slice(&sec.data);
        let pad_to_mem = pad_last_to_mem || pos + 1 < secs.len();
        if pad_to_mem && (sec.data.len() as i64) < sec.memory_size {
            buf.resize(local_start + sec.memory_size as usize, 0);
        }

        let sec_base = sec_bases[&sref];
        let archive = &units[sref.unit].archive;
        for rel in archive.relocs.iter().filter(|r| r.section == sref.sec) {
            let target_addr = match rel.target {
                RelocTarget::Section(ts) => {
                    sec_bases[&SecRef {
                        unit: sref.unit,
                        sec: ts,
                    }]
                }
                RelocTarget::Export(e) => {
                    let exp = &archive.exports[e as usize];
                    sec_bases[&SecRef {
                        unit: sref.unit,
                        sec: exp.section,
                    }] + exp.offset
                }
                RelocTarget::Import(i) => {
                    let imp = &archive.imports[i as usize];
                    let prov = exports[&imp.name];
                    sec_bases[&SecRef {
                        unit: prov.unit,
                        sec: prov.sec,
                    }] + prov.offset
                }
            };
            let reloc_site = i128::from(sec_base) + i128::from(rel.offset);
            let value = match rel.kind {
                RelocKind::Abs27 | RelocKind::Abs9 => {
                    i128::from(target_addr) + i128::from(rel.addend)
                }
                RelocKind::Rel27 | RelocKind::Rel9 => {
                    i128::from(target_addr) + i128::from(rel.addend) - reloc_site
                }
            };
            if (rel.offset as usize)
                + match rel.kind {
                    RelocKind::Abs27 | RelocKind::Rel27 => 27,
                    RelocKind::Abs9 | RelocKind::Rel9 => 9,
                }
                > sec.data.len()
            {
                return Err(TlibError::InvalidFormat(format!(
                    "reloc at {} in section '{}' extends past initialized data",
                    rel.offset, sec.name
                )));
            }
            patch_field(
                &mut buf[local_start..],
                &sec.name,
                rel.offset,
                rel.kind,
                value,
            )?;
        }
    }
    Ok(buf)
}
