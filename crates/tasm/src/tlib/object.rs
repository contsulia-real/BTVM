use std::collections::{HashMap, HashSet};

use btvm::core::{M, Trit, Width, encode_balanced_i64};
use btvm::pkg_meta::{DynaNeed, PackageMeta};

use crate::assembler::AsmError;
use crate::assembler::expr::{
    Checked, Expr, Field, Operator, Symbol, Symbols, Term, check_name, fit, identifier, on_line,
    parse_trit,
};
use crate::assembler::operand::{
    AddressBase, InstructionPlan, arguments, parse_source_comment, parse_var_comment,
    split_comment, utf8_literal,
};
use crate::directives::{
    parse_dyna_import_directive, parse_dyna_need_directive, parse_meta_directive,
};

use super::{
    RelocKind, RelocTarget, SectionKind, TlibArchive, TlibDynaImport, TlibExport, TlibImport,
    TlibReloc, TlibSection,
};

pub type ExecLabel = (u32, i64, String);
pub type SourceLineEntry = (u32, i64, String, u32);
pub type AssembledObjectWithVars = (
    TlibArchive,
    Vec<ExecLabel>,
    Vec<SourceLineEntry>,
    Vec<DebugVar>,
);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DebugVar {
    pub section: u32,
    pub func_label: String,
    pub name: String,
    pub fp_offset: i64,
    pub width_trits: i64,
    pub indirect: bool,
    pub type_name: String,
}

fn is_bb_or_local_label(name: &str) -> bool {
    name.starts_with("__L_")
        || name.rsplit_once("_bb").is_some_and(|(p, s)| {
            !p.is_empty() && !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
        })
}

#[derive(Clone, Copy)]
enum RelocRef {
    Section(u32),
    Import(u32),
}

#[derive(Clone, Copy)]
struct AffineVal {
    target: Option<(RelocRef, i64)>,
    offset: i128,
}

enum ObjItem<'a> {
    Instruction {
        line: usize,
        offset: i64,
        plan: InstructionPlan<'a>,
    },
    Word {
        line: usize,
        offset: i64,
        width: Width,
        field: Field<'a>,
    },
    Utf8 {
        text: String,
    },
    Trits {
        seq: &'a str,
    },
    Zero {
        size: i64,
    },
}

struct ObjSection<'a> {
    name: String,
    kind: SectionKind,
    size: i64,
    reserving: bool,
    items: Vec<ObjItem<'a>>,
}

struct PendingExport {
    line: usize,
    name: String,
    abi_fingerprint: i64,
}

struct PendingDynaImport<'a> {
    line: usize,
    need_idx: u32,
    symbol: String,
    abi_fingerprint: i64,
    slot_expr: Expr<'a>,
}

struct ObjBuilder<'a> {
    const_syms: Symbols<'a>,
    deferred_equs: HashMap<&'a str, (usize, Expr<'a>)>,
    labels: HashMap<&'a str, (u32, i64)>,
    defined_names: HashSet<&'a str>,
    import_indices: HashMap<String, u32>,
    imports: Vec<TlibImport>,
    pending_exports: Vec<PendingExport>,
    meta: Option<PackageMeta>,
    dyna_needs: Vec<DynaNeed>,
    pending_dyna_imports: Vec<PendingDynaImport<'a>>,
    sections: Vec<ObjSection<'a>>,
    section_names: HashSet<String>,
    exec_labels: Vec<ExecLabel>,
    source_lines: Vec<SourceLineEntry>,
    vars: Vec<DebugVar>,
    current_exec: Option<(u32, String)>,
    current_file: Option<String>,
    current_line: Option<u32>,
    last_recorded_src: Option<(String, u32)>,
}

impl<'a> ObjBuilder<'a> {
    fn new() -> Self {
        Self {
            const_syms: HashMap::new(),
            deferred_equs: HashMap::new(),
            labels: HashMap::new(),
            defined_names: HashSet::new(),
            import_indices: HashMap::new(),
            imports: Vec::new(),
            pending_exports: Vec::new(),
            meta: None,
            dyna_needs: Vec::new(),
            pending_dyna_imports: Vec::new(),
            sections: Vec::new(),
            section_names: HashSet::new(),
            exec_labels: Vec::new(),
            source_lines: Vec::new(),
            vars: Vec::new(),
            current_exec: None,
            current_file: None,
            current_line: None,
            last_recorded_src: None,
        }
    }

    fn define_name(&mut self, name: &'a str) -> Checked<()> {
        if !self.defined_names.insert(name) {
            return Err(format!("duplicate symbol '{name}'"));
        }
        Ok(())
    }

    fn parse_i64_literal(&self, raw: &str) -> Checked<i64> {
        let expr = Expr::parse(raw.trim(), &self.const_syms)?;
        let val = self.eval_affine(&expr, &mut Vec::new())?;
        if val.target.is_some() {
            return Err("expected constant integer expression".into());
        }
        fit(val.offset, Width::W27)
    }

    fn eval_affine(&self, expr: &Expr<'a>, visiting: &mut Vec<&'a str>) -> Checked<AffineVal> {
        match expr {
            Expr::Constant(v) => Ok(AffineVal {
                target: None,
                offset: *v,
            }),
            Expr::Deferred(terms) => {
                let mut stack: Vec<AffineVal> = Vec::with_capacity(terms.len());
                for term in terms {
                    let val = match *term {
                        Term::Number(v) => AffineVal {
                            target: None,
                            offset: v,
                        },
                        Term::Equ(_) => unreachable!("const_syms only inserts Constant"),
                        Term::Label(name) => {
                            if let Some(&(sec, off)) = self.labels.get(name) {
                                AffineVal {
                                    target: Some((RelocRef::Section(sec), off)),
                                    offset: 0,
                                }
                            } else if let Some(&imp_idx) = self.import_indices.get(name) {
                                AffineVal {
                                    target: Some((RelocRef::Import(imp_idx), 0)),
                                    offset: 0,
                                }
                            } else if let Some((_, equ_expr)) = self.deferred_equs.get(name) {
                                if visiting.contains(&name) {
                                    return Err(format!("cyclic .equ definition '{name}'"));
                                }
                                visiting.push(name);
                                let res = self.eval_affine(equ_expr, visiting);
                                visiting.pop();
                                res?
                            } else {
                                return Err(format!("undefined symbol '{name}'"));
                            }
                        }
                        Term::Op(op) => {
                            let rhs = stack.pop().unwrap();
                            match op {
                                Operator::Positive => rhs,
                                Operator::Negative => {
                                    if rhs.target.is_some() {
                                        return Err("cannot negate a relocatable symbol".into());
                                    }
                                    AffineVal {
                                        target: None,
                                        offset: rhs
                                            .offset
                                            .checked_neg()
                                            .ok_or("expression overflow")?,
                                    }
                                }
                                Operator::Add => {
                                    let lhs = stack.pop().unwrap();
                                    let target = match (lhs.target, rhs.target) {
                                        (None, r) => r,
                                        (l, None) => l,
                                        (Some(_), Some(_)) => {
                                            return Err(
                                                "cannot add two relocatable addresses".into()
                                            );
                                        }
                                    };
                                    AffineVal {
                                        target,
                                        offset: lhs
                                            .offset
                                            .checked_add(rhs.offset)
                                            .ok_or("expression overflow")?,
                                    }
                                }
                                Operator::Subtract => {
                                    let lhs = stack.pop().unwrap();
                                    let (target, extra_off) = match (lhs.target, rhs.target) {
                                        (l, None) => (l, 0i128),
                                        (
                                            Some((RelocRef::Section(ls), lo)),
                                            Some((RelocRef::Section(rs), ro)),
                                        ) if ls == rs => (None, i128::from(lo) - i128::from(ro)),
                                        _ => {
                                            return Err(
                                                "cannot subtract unrelated relocatable symbols"
                                                    .into(),
                                            );
                                        }
                                    };
                                    AffineVal {
                                        target,
                                        offset: lhs
                                            .offset
                                            .checked_sub(rhs.offset)
                                            .and_then(|v| v.checked_add(extra_off))
                                            .ok_or("expression overflow")?,
                                    }
                                }
                                Operator::Open => unreachable!(),
                            }
                        }
                    };
                    stack.push(val);
                }
                Ok(stack[0])
            }
        }
    }

    fn parse_section_kind(raw: &str) -> Checked<SectionKind> {
        match raw {
            "rx" | "code" => Ok(SectionKind::Code),
            "r" | "ro" | "rodata" => Ok(SectionKind::RoData),
            "rw" | "data" => Ok(SectionKind::Data),
            "bss" => Ok(SectionKind::Bss),
            _ => Err(format!(
                "unknown section kind '{raw}', expected rx, r, rw, or bss"
            )),
        }
    }

    fn read_line(&mut self, source: &'a str, line: usize) -> Checked<()> {
        let (code, comment) = split_comment(source);
        if let Some(comment) = comment {
            parse_source_comment(comment, &mut self.current_file, &mut self.current_line);
            if let (
                Some((sec, fn_label)),
                Some((name, fp_offset, width_trits, indirect, type_name)),
            ) = (&self.current_exec, parse_var_comment(comment))
            {
                self.vars.push(DebugVar {
                    section: *sec,
                    func_label: fn_label.clone(),
                    name,
                    fp_offset,
                    width_trits,
                    indirect,
                    type_name,
                });
            }
        }
        let mut input = code.trim();
        let label = identifier(input);
        if let Some(rest) = input[label.len()..].trim_start().strip_prefix(':') {
            check_name(label)?;
            let (sec_idx, offset, is_exec) = {
                let idx = self
                    .sections
                    .len()
                    .checked_sub(1)
                    .ok_or("label requires an active .section")?;
                let sec = &self.sections[idx];
                (idx as u32, sec.size, sec.kind == SectionKind::Code)
            };
            self.define_name(label)?;
            self.labels.insert(label, (sec_idx, offset));
            if is_exec {
                self.exec_labels.push((sec_idx, offset, label.to_string()));
                if !is_bb_or_local_label(label) {
                    self.current_exec = Some((sec_idx, label.to_string()));
                }
                self.last_recorded_src = None;
            }
            input = rest.trim_start();
        }
        if input.is_empty() {
            return Ok(());
        }
        let (command, args) = input
            .split_once(char::is_whitespace)
            .map_or((input, ""), |(cmd, args)| (cmd, args.trim_start()));
        match command {
            ".section" => {
                let parts = arguments(args, 2)?;
                let name = parts[0];
                check_name(name)?;
                if !self.section_names.insert(name.to_string()) {
                    return Err(format!("duplicate section '{name}'"));
                }
                let kind = Self::parse_section_kind(parts[1])?;
                if kind != SectionKind::Code {
                    self.current_exec = None;
                    self.current_file = None;
                    self.current_line = None;
                }
                self.last_recorded_src = None;
                self.sections.push(ObjSection {
                    name: name.to_string(),
                    kind,
                    size: 0,
                    reserving: false,
                    items: Vec::new(),
                });
            }
            ".export" => {
                let (sym, abi) = if let Some((l, r)) = args.split_once(',') {
                    (l.trim(), self.parse_i64_literal(r)?)
                } else {
                    (args.trim(), 0)
                };
                check_name(sym)?;
                self.pending_exports.push(PendingExport {
                    line,
                    name: sym.to_string(),
                    abi_fingerprint: abi,
                });
            }
            ".extern" => {
                let (sym, abi) = if let Some((l, r)) = args.split_once(',') {
                    (l.trim(), self.parse_i64_literal(r)?)
                } else {
                    (args.trim(), 0)
                };
                check_name(sym)?;
                if let Some(&idx) = self.import_indices.get(sym) {
                    let existing = &self.imports[idx as usize];
                    if existing.abi_fingerprint != abi && existing.abi_fingerprint != 0 && abi != 0
                    {
                        return Err(format!(
                            "conflicting ABI fingerprints for .extern '{sym}': {} vs {abi}",
                            existing.abi_fingerprint
                        ));
                    }
                    return Ok(());
                }
                if self.defined_names.contains(sym) {
                    return Err(format!("symbol '{sym}' already defined locally"));
                }
                let idx = self.imports.len() as u32;
                self.import_indices.insert(sym.to_string(), idx);
                self.imports.push(TlibImport {
                    name: sym.to_string(),
                    abi_fingerprint: abi,
                });
            }
            ".equ" => {
                let parts = arguments(args, 2)?;
                let name = parts[0];
                check_name(name)?;
                self.define_name(name)?;
                match Expr::parse(parts[1], &self.const_syms)? {
                    Expr::Constant(val) => {
                        self.const_syms.insert(name, Symbol::Constant(val));
                    }
                    expr => {
                        self.deferred_equs.insert(name, (line, expr));
                    }
                }
            }
            ".meta" => {
                if self.meta.is_some() {
                    return Err(".meta may only be declared once".into());
                }
                self.meta = Some(parse_meta_directive(args)?);
            }
            ".dyna_need" => {
                self.dyna_needs.push(parse_dyna_need_directive(args)?);
            }
            ".dyna_import" => {
                let (need_idx, symbol, abi_fingerprint, slot_expr_str) =
                    parse_dyna_import_directive(args)?;
                let slot_expr = Expr::parse(slot_expr_str, &self.const_syms)?;
                self.pending_dyna_imports.push(PendingDynaImport {
                    line,
                    need_idx,
                    symbol,
                    abi_fingerprint,
                    slot_expr,
                });
            }
            _ => {
                let sec_idx = self
                    .sections
                    .len()
                    .checked_sub(1)
                    .ok_or("data or instruction requires an active .section")?;
                if command == ".reserve" {
                    let count = self.parse_count(args)?;
                    let sec = &mut self.sections[sec_idx];
                    sec.size = sec.size.checked_add(count).ok_or("section size overflow")?;
                    sec.reserving = true;
                    return Ok(());
                }
                let (sec_kind, reserving, off) = {
                    let sec = &self.sections[sec_idx];
                    (sec.kind, sec.reserving, sec.size)
                };
                if sec_kind == SectionKind::Bss {
                    return Err("BSS sections only allow labels and .reserve".into());
                }
                if reserving {
                    return Err("cannot emit initialized data after .reserve".into());
                }
                let (item, size) = match command {
                    ".trit" | ".triplet" | ".tryte" | ".word" => {
                        let width = match command {
                            ".trit" => Width::W1,
                            ".triplet" => Width::W3,
                            ".tryte" => Width::W9,
                            _ => Width::W27,
                        };
                        let field = Field::new(Expr::parse(args, &self.const_syms)?, Some(width));
                        (
                            ObjItem::Word {
                                line,
                                offset: off,
                                width,
                                field,
                            },
                            i64::from(width.trits()),
                        )
                    }
                    ".utf8" => {
                        let text = utf8_literal(args)?;
                        let size = i64::try_from(text.len())
                            .ok()
                            .and_then(|n| n.checked_mul(9))
                            .ok_or("UTF-8 string too long")?;
                        (ObjItem::Utf8 { text }, size)
                    }
                    ".trits" => {
                        let seq = args
                            .strip_prefix('"')
                            .and_then(|s| s.strip_suffix('"'))
                            .ok_or("expected a quoted trit sequence")?;
                        if seq.bytes().any(|b| parse_trit(b).is_none()) {
                            return Err(".trits accepts only '-', '0', and '+'".into());
                        }
                        let size = i64::try_from(seq.len()).map_err(|_| "trits too long")?;
                        (ObjItem::Trits { seq }, size)
                    }
                    ".zero" => {
                        let size = self.parse_count(args)?;
                        (ObjItem::Zero { size }, size)
                    }
                    d if d.starts_with('.') => {
                        return Err(format!("unknown directive '{d}'"));
                    }
                    _ => {
                        let is_exec = sec_kind == SectionKind::Code;
                        let plan = InstructionPlan::parse(command, args, off, &self.const_syms)?;
                        let size = plan.encode(|_| Ok(0))?.len() as i64;
                        if is_exec
                            && let (Some(file), Some(ln)) = (&self.current_file, self.current_line)
                        {
                            let changed = self
                                .last_recorded_src
                                .as_ref()
                                .is_none_or(|(f, l)| f != file || *l != ln);
                            if changed {
                                self.source_lines
                                    .push((sec_idx as u32, off, file.clone(), ln));
                                self.last_recorded_src = Some((file.clone(), ln));
                            }
                        }
                        (
                            ObjItem::Instruction {
                                line,
                                offset: off,
                                plan,
                            },
                            size,
                        )
                    }
                };
                let sec = &mut self.sections[sec_idx];
                sec.size = sec.size.checked_add(size).ok_or("section size overflow")?;
                sec.items.push(item);
            }
        }
        Ok(())
    }

    fn parse_count(&self, args: &'a str) -> Checked<i64> {
        let expr = Expr::parse(args, &self.const_syms)?;
        let val = self.eval_affine(&expr, &mut Vec::new())?;
        if val.target.is_some() {
            return Err("length must be a constant expression".into());
        }
        if !(0..=i128::from(M)).contains(&val.offset) {
            return Err(format!("length {} is outside 0..={M}", val.offset));
        }
        Ok(val.offset as i64)
    }

    fn resolve_field_reloc(
        &self,
        cur_sec: u32,
        instr_or_item_off: i64,
        field_off_from_start: i64,
        field: &Field<'a>,
        base: AddressBase,
        relocs: &mut Vec<TlibReloc>,
    ) -> Checked<i64> {
        let val = self.eval_affine(&field.expr, &mut Vec::new())?;
        let Some((rel_ref, ref_off)) = val.target else {
            return fit(val.offset, field.width);
        };
        let combined = i128::from(ref_off)
            .checked_add(val.offset)
            .ok_or("relocation addend overflow")?;
        let rel_delta = i128::from(instr_or_item_off) + i128::from(field_off_from_start);
        if base == AddressBase::Pc
            && let RelocRef::Section(sec) = rel_ref
            && sec == cur_sec
        {
            return fit(combined, field.width);
        }
        let target = match rel_ref {
            RelocRef::Section(s) => RelocTarget::Section(s),
            RelocRef::Import(i) => RelocTarget::Import(i),
        };
        let (kind, addend) = match (base, field.width) {
            (AddressBase::Absolute, Width::W27) => (RelocKind::Abs27, combined),
            (AddressBase::Absolute, Width::W9) => (RelocKind::Abs9, combined),
            (AddressBase::Pc, Width::W27) => (RelocKind::Rel27, combined + rel_delta),
            (AddressBase::Pc, Width::W9) => (RelocKind::Rel9, combined + rel_delta),
            _ => {
                return Err("relocatable symbol requires a 9T or 27T address/word field".into());
            }
        };
        let addend_i64 = i64::try_from(addend).map_err(|_| "relocation addend overflow")?;
        relocs.push(TlibReloc {
            section: cur_sec,
            offset: instr_or_item_off + field_off_from_start,
            target,
            kind,
            addend: addend_i64,
        });
        Ok(0)
    }

    fn finish(self) -> Result<AssembledObjectWithVars, AsmError> {
        let mut exports = Vec::with_capacity(self.pending_exports.len());
        let mut seen_exports = HashSet::new();
        for exp in &self.pending_exports {
            if !seen_exports.insert(exp.name.as_str()) {
                return Err(AsmError {
                    line: exp.line,
                    message: format!("duplicate .export '{}'", exp.name),
                });
            }
            let &(section, offset) =
                self.labels.get(exp.name.as_str()).ok_or_else(|| AsmError {
                    line: exp.line,
                    message: format!(
                        ".export symbol '{}' is not defined in any section",
                        exp.name
                    ),
                })?;
            exports.push(TlibExport {
                name: exp.name.clone(),
                section,
                offset,
                abi_fingerprint: exp.abi_fingerprint,
                metadata: Vec::new(),
            });
        }

        let mut sections = Vec::with_capacity(self.sections.len());
        let mut relocs = Vec::new();
        for (sec_idx, sec) in self.sections.iter().enumerate() {
            let sec_u32 = sec_idx as u32;
            let mut data: Vec<Trit> = Vec::new();
            for item in &sec.items {
                match item {
                    ObjItem::Instruction { line, offset, plan } => {
                        let trits = on_line(
                            plan.encode_with_offsets(|field, field_off, base| {
                                self.resolve_field_reloc(
                                    sec_u32,
                                    *offset,
                                    field_off,
                                    field,
                                    base,
                                    &mut relocs,
                                )
                            }),
                            *line,
                        )?;
                        data.extend(trits);
                    }
                    ObjItem::Word {
                        line,
                        offset,
                        width,
                        field,
                    } => {
                        let v = on_line(
                            self.resolve_field_reloc(
                                sec_u32,
                                *offset,
                                0,
                                field,
                                AddressBase::Absolute,
                                &mut relocs,
                            ),
                            *line,
                        )?;
                        data.extend(
                            encode_balanced_i64(v, width.trits() as usize)
                                .expect("validated field"),
                        );
                    }
                    ObjItem::Utf8 { text, .. } => {
                        for byte in text.bytes() {
                            data.extend(encode_balanced_i64(byte.into(), 9).expect("byte fits 9T"));
                        }
                    }
                    ObjItem::Trits { seq, .. } => {
                        data.extend(seq.bytes().map(|b| parse_trit(b).unwrap()));
                    }
                    ObjItem::Zero { size } => {
                        data.extend(std::iter::repeat_n(0, *size as usize));
                    }
                }
            }
            sections.push(TlibSection {
                name: sec.name.clone(),
                kind: sec.kind,
                memory_size: sec.size,
                data,
            });
        }

        let mut dyna_imports = Vec::with_capacity(self.pending_dyna_imports.len());
        for imp in &self.pending_dyna_imports {
            if imp.need_idx as usize >= self.dyna_needs.len() {
                return Err(AsmError {
                    line: imp.line,
                    message: format!(
                        ".dyna_import need_idx {} out of range ({} needs declared)",
                        imp.need_idx,
                        self.dyna_needs.len()
                    ),
                });
            }
            let val = on_line(self.eval_affine(&imp.slot_expr, &mut Vec::new()), imp.line)?;
            let Some((RelocRef::Section(sec), base_off)) = val.target else {
                return Err(AsmError {
                    line: imp.line,
                    message: format!(
                        ".dyna_import '{}' slot must resolve to a label in an RW section",
                        imp.symbol
                    ),
                });
            };
            let target_sec = &self.sections[sec as usize];
            if target_sec.kind != SectionKind::Data {
                return Err(AsmError {
                    line: imp.line,
                    message: format!(
                        ".dyna_import '{}' slot in section '{}' must have rw permissions",
                        imp.symbol, target_sec.name
                    ),
                });
            }
            let slot_off = i128::from(base_off)
                .checked_add(val.offset)
                .and_then(|v| i64::try_from(v).ok())
                .ok_or_else(|| AsmError {
                    line: imp.line,
                    message: format!(".dyna_import '{}' slot offset overflow", imp.symbol),
                })?;
            if slot_off < 0 || i128::from(slot_off) + 27 > i128::from(target_sec.size) {
                return Err(AsmError {
                    line: imp.line,
                    message: format!(
                        ".dyna_import '{}' slot at offset {slot_off} is out of bounds for section '{}'",
                        imp.symbol, target_sec.name
                    ),
                });
            }
            dyna_imports.push(TlibDynaImport {
                need_idx: imp.need_idx,
                symbol: imp.symbol.clone(),
                abi_fingerprint: imp.abi_fingerprint,
                section: sec,
                offset: slot_off,
            });
        }

        let archive = TlibArchive {
            meta: self.meta.unwrap_or_else(PackageMeta::default_unnamed),
            sections,
            exports,
            imports: self.imports,
            relocs,
            stubs: Vec::new(),
            dyna_needs: self.dyna_needs,
            dyna_imports,
        };
        Ok((archive, self.exec_labels, self.source_lines, self.vars))
    }
}

/// Assembles relocatable TASM source (using `.section`, `.export`, `.extern`) into a `TlibArchive`
/// along with section-relative execution labels and source line locations for `.map` emission.
pub fn assemble_object(
    source: &str,
) -> Result<(TlibArchive, Vec<ExecLabel>, Vec<SourceLineEntry>), AsmError> {
    let (arc, labels, lines, _) = assemble_object_with_vars(source)?;
    Ok((arc, labels, lines))
}

/// Like [`assemble_object`], also returning parsed `; var ...` debug variable records.
pub fn assemble_object_with_vars(source: &str) -> Result<AssembledObjectWithVars, AsmError> {
    let mut builder = ObjBuilder::new();
    for (idx, line) in source.lines().enumerate() {
        let line_no = idx + 1;
        on_line(builder.read_line(line, line_no), line_no)?;
    }
    builder.finish()
}
