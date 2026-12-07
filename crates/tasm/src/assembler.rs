//! Two-pass assembler for TASM.

use std::collections::HashSet;

use btvm::core::{H, Trit, Width, encode_balanced_i64};
use btvm::memory::Permissions;
use btvm::perm::PermissionManifest;
use btvm::pkg_meta::{DynaImport, DynaNeed, PackageMeta};
use btvm::tef::{TefError, TefProgram, TefSegment};

use crate::directives::{
    parse_dyna_import_directive, parse_dyna_need_directive, parse_meta_directive,
    parse_perm_directive,
};

pub(crate) mod expr;
pub(crate) mod operand;
#[cfg(test)]
mod tests;

pub use expr::AsmError;
use expr::{
    Checked, Expr, Field, Symbol, Symbols, check_name, fit, identifier, on_line, parse_trit,
};
use operand::{
    InstructionPlan, arguments, count, parse_source_comment, parse_var_comment, permissions,
    split_comment, utf8_literal,
};

enum Item<'a> {
    Instruction(InstructionPlan<'a>),
    Integer(Field<'a>),
    Trits(&'a str),
    Utf8(String),
    Zero(i64),
}

impl<'a> Item<'a> {
    fn emit(
        self,
        data: &mut Vec<Trit>,
        symbols: &Symbols<'a>,
        equs: &[Option<i128>],
    ) -> Checked<()> {
        match self {
            Self::Instruction(instruction) => {
                let trits = instruction.encode(|field| field.value(symbols, equs))?;
                reserve_data(data, trits.len())?;
                data.extend(trits);
            }
            Self::Integer(field) => {
                let width = field.width.trits() as usize;
                let value = field.value(symbols, equs)?;
                reserve_data(data, width)?;
                data.extend(encode_balanced_i64(value, width).expect("validated field"));
            }
            Self::Utf8(string) => {
                reserve_data(
                    data,
                    string.len().checked_mul(9).ok_or("UTF-8 string too long")?,
                )?;
                for byte in string.bytes() {
                    data.extend(encode_balanced_i64(byte.into(), 9).expect("byte fits in 9T"));
                }
            }
            Self::Trits(trits) => {
                reserve_data(data, trits.len())?;
                data.extend(trits.bytes().filter_map(parse_trit));
            }
            Self::Zero(count) => {
                let count =
                    usize::try_from(count).map_err(|_| TefError::AllocationFailed.to_string())?;
                reserve_data(data, count)?;
                data.resize(data.len() + count, 0);
            }
        }
        Ok(())
    }
}

fn reserve_data(data: &mut Vec<Trit>, count: usize) -> Checked<()> {
    data.try_reserve(count)
        .map_err(|_| TefError::AllocationFailed.to_string())
}

struct Segment<'a> {
    line: usize,
    address: i64,
    perms: Permissions,
    size: i64,
    reserving: bool,
    items: Vec<(usize, Item<'a>)>,
}

impl Segment<'_> {
    fn grow(&mut self, size: i64) -> Checked<()> {
        if size > H - self.address + 1 - self.size {
            return Err("segment extends past the end of the address space".into());
        }
        self.size += size;
        Ok(())
    }
}

#[derive(Default)]
struct Equs<'a> {
    definitions: Vec<(usize, Expr<'a>)>,
    values: Vec<Option<i128>>,
}

impl<'a> Equs<'a> {
    fn define_deferred(&mut self, line: usize, expr: Expr<'a>) -> Symbol {
        let index = self.definitions.len();
        self.definitions.push((line, expr));
        self.values.push(None);
        Symbol::DeferredEqu(index)
    }

    fn layout_value(&mut self, expr: &Expr<'a>, symbols: &Symbols<'a>) -> Checked<i128> {
        if let Expr::Constant(value) = expr {
            return Ok(*value);
        }
        let value = |expr: &Expr<'a>, values: &[Option<i128>]| {
            expr.value(symbols, values).map_err(|error| {
                format!("layout expression cannot be determined in the first pass: {error}")
            })
        };
        // Follow only referenced definitions. Their values may become available as
        // labels are declared, but a cached value does not change label dependency.
        let mut pending = vec![(None, expr.equ_references())];
        while let Some((_, references)) = pending.last_mut() {
            if let Some(index) = references.next() {
                if self.values[index].is_none() {
                    pending.push((Some(index), self.definitions[index].1.equ_references()));
                }
            } else if let (Some(index), _) = pending.pop().unwrap() {
                self.values[index] = Some(value(&self.definitions[index].1, &self.values)?);
            }
        }
        value(expr, &self.values)
    }

    fn resolve(mut self, symbols: &Symbols<'a>) -> Result<Vec<Option<i128>>, AsmError> {
        for (index, (line, expr)) in self.definitions.into_iter().enumerate() {
            if self.values[index].is_none() {
                self.values[index] = Some(on_line(expr.value(symbols, &self.values), line)?);
            }
        }
        Ok(self.values)
    }
}

#[derive(Default)]
struct Layout<'a> {
    symbols: Symbols<'a>,
    equs: Equs<'a>,
    names: HashSet<&'a str>,
    segments: Vec<Segment<'a>>,
    entry: Option<(usize, Expr<'a>)>,
    meta: Option<PackageMeta>,
    perms: Vec<String>,
    dyna_needs: Vec<DynaNeed>,
    pending_dyna_imports: Vec<(usize, u32, String, i64, Expr<'a>)>,
    exec_labels: Vec<(i64, String)>,
    source_lines: Vec<(i64, String, u32)>,
    vars: Vec<(String, String, i64, i64, bool, String)>,
    current_exec_label: Option<String>,
    current_file: Option<String>,
    current_line: Option<u32>,
    last_recorded_src: Option<(String, u32)>,
}

fn is_bb_or_local_label(name: &str) -> bool {
    name.starts_with("__L_")
        || name.rsplit_once("_bb").is_some_and(|(p, s)| {
            !p.is_empty() && !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
        })
}

impl<'a> Layout<'a> {
    fn read_line(&mut self, source: &'a str, line: usize) -> Checked<()> {
        let (code, comment) = split_comment(source);
        if let Some(comment) = comment {
            parse_source_comment(comment, &mut self.current_file, &mut self.current_line);
            if let (Some(fn_label), Some((name, fp_off, width, indirect, ty_name))) =
                (&self.current_exec_label, parse_var_comment(comment))
            {
                self.vars
                    .push((fn_label.clone(), name, fp_off, width, indirect, ty_name));
            }
        }
        let mut input = code.trim();
        let label = identifier(input);
        if let Some(rest) = input[label.len()..].trim_start().strip_prefix(':') {
            check_name(label)?;
            let (addr, is_exec) = {
                let segment = self
                    .segments
                    .last()
                    .ok_or("label requires an active segment")?;
                (segment.address + segment.size, segment.perms.exec)
            };
            self.define(label, Symbol::Label(addr))?;
            if is_exec {
                self.exec_labels.push((addr, label.to_string()));
                if !is_bb_or_local_label(label) {
                    self.current_exec_label = Some(label.to_string());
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
            ".entry" => {
                if self.entry.is_some() {
                    return Err(".entry may only be declared once".into());
                }
                self.entry = Some((line, Expr::parse(args, &self.symbols)?));
            }
            ".meta" => {
                if self.meta.is_some() {
                    return Err(".meta may only be declared once".into());
                }
                self.meta = Some(parse_meta_directive(args)?);
            }
            ".perm" => {
                self.perms.push(parse_perm_directive(args)?);
            }
            ".dyna_need" => {
                self.dyna_needs.push(parse_dyna_need_directive(args)?);
            }
            ".dyna_import" => {
                let (need_idx, symbol, abi_fingerprint, slot_expr_str) =
                    parse_dyna_import_directive(args)?;
                let slot_expr = Expr::parse(slot_expr_str, &self.symbols)?;
                self.pending_dyna_imports.push((
                    line,
                    need_idx,
                    symbol,
                    abi_fingerprint,
                    slot_expr,
                ));
            }
            ".segment" => {
                let args = arguments(args, 3)?;
                let name = args[0];
                check_name(name)?;
                if !self.names.insert(name) {
                    return Err(format!("duplicate segment name '{name}'"));
                }
                let address = fit(
                    self.equs
                        .layout_value(&Expr::parse(args[1], &self.symbols)?, &self.symbols)?,
                    Width::W27,
                )?;
                let perms = permissions(args[2])?;
                if !perms.exec {
                    self.current_exec_label = None;
                    self.current_file = None;
                    self.current_line = None;
                }
                self.last_recorded_src = None;
                self.segments.push(Segment {
                    line,
                    address,
                    perms,
                    size: 0,
                    reserving: false,
                    items: Vec::new(),
                });
            }
            ".equ" => {
                let args = arguments(args, 2)?;
                let name = args[0];
                check_name(name)?;
                let symbol = match Expr::parse(args[1], &self.symbols)? {
                    Expr::Constant(value) => Symbol::Constant(value),
                    expr => self.equs.define_deferred(line, expr),
                };
                self.define(name, symbol)?;
            }
            _ => {
                let segment = self
                    .segments
                    .last_mut()
                    .ok_or("data or instruction requires an active segment")?;
                if command == ".reserve" {
                    segment.grow(count(args, &self.symbols, &mut self.equs)?)?;
                    segment.reserving = true;
                    return Ok(());
                }
                if segment.reserving {
                    return Err(
                        "cannot emit initialized data or instructions after .reserve".into(),
                    );
                }
                let (item, size) = match command {
                    ".trit" | ".triplet" | ".tryte" | ".word" => {
                        let width = match command {
                            ".trit" => Width::W1,
                            ".triplet" => Width::W3,
                            ".tryte" => Width::W9,
                            _ => Width::W27,
                        };
                        let field = Field::new(Expr::parse(args, &self.symbols)?, Some(width));
                        (Item::Integer(field), i64::from(width.trits()))
                    }
                    ".utf8" => {
                        let string = utf8_literal(args)?;
                        let size = i64::try_from(string.len())
                            .ok()
                            .and_then(|len| len.checked_mul(9))
                            .ok_or("UTF-8 string too long")?;
                        (Item::Utf8(string), size)
                    }
                    ".trits" => {
                        let sequence = args
                            .strip_prefix('"')
                            .and_then(|s| s.strip_suffix('"'))
                            .ok_or("expected a quoted trit sequence")?;
                        if sequence.bytes().any(|b| parse_trit(b).is_none()) {
                            return Err(".trits accepts only '-', '0', and '+'".into());
                        }
                        let size = i64::try_from(sequence.len())
                            .map_err(|_| "trit sequence is too long")?;
                        (Item::Trits(sequence), size)
                    }
                    ".zero" => {
                        let size = count(args, &self.symbols, &mut self.equs)?;
                        (Item::Zero(size), size)
                    }
                    directive if directive.starts_with('.') => {
                        return Err(format!("unknown directive '{directive}'"));
                    }
                    _ => {
                        let pc = segment.address + segment.size;
                        let is_exec = segment.perms.exec;
                        let instruction = InstructionPlan::parse(command, args, pc, &self.symbols)?;
                        // All field widths are fixed. Encoding zeroes gives the exact length.
                        let size = instruction.encode(|_| Ok(0))?.len() as i64;
                        if is_exec
                            && let (Some(file), Some(ln)) = (&self.current_file, self.current_line)
                        {
                            let changed = self
                                .last_recorded_src
                                .as_ref()
                                .is_none_or(|(f, l)| f != file || *l != ln);
                            if changed {
                                self.source_lines.push((pc, file.clone(), ln));
                                self.last_recorded_src = Some((file.clone(), ln));
                            }
                        }
                        (Item::Instruction(instruction), size)
                    }
                };
                segment.grow(size)?;
                segment.items.push((line, item));
            }
        }
        Ok(())
    }

    fn define(&mut self, name: &'a str, symbol: Symbol) -> Checked<()> {
        if self.symbols.insert(name, symbol).is_some() {
            return Err(format!("duplicate symbol '{name}'"));
        }
        Ok(())
    }

    fn format_map(&self) -> String {
        use std::fmt::Write;
        let mut out = String::from("# BTVM symbol map v1\n");
        let mut labels = self.exec_labels.clone();
        labels.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        labels.dedup();
        for (pc, name) in labels {
            let _ = writeln!(out, "L {pc} {name}");
        }
        let mut lines = self.source_lines.clone();
        lines.sort_by_key(|a| a.0);
        lines.dedup_by_key(|(pc, _, _)| *pc);
        for (pc, file, line) in lines {
            let _ = writeln!(out, "S {pc} {file}:{line}");
        }
        let mut vars = self.vars.clone();
        vars.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.1.cmp(&b.1))
        });
        vars.dedup();
        for (func_label, name, fp_off, width, indirect, ty_name) in vars {
            let _ = writeln!(
                out,
                "V {func_label} {name} {fp_off} {width} {} {ty_name}",
                u8::from(indirect)
            );
        }
        out
    }

    fn emit(self, last_line: usize) -> Result<TefProgram, AsmError> {
        let (entry_line, entry) =
            on_line(self.entry.ok_or(".entry is required".into()), last_line)?;
        let equs = self.equs.resolve(&self.symbols)?;
        let entry = on_line(
            entry
                .value(&self.symbols, &equs)
                .and_then(|v| fit(v, Width::W27)),
            entry_line,
        )?;
        let segments: Vec<TefSegment> = self
            .segments
            .iter()
            .map(|segment| TefSegment {
                address: segment.address,
                memory_size: segment.size,
                perms: segment.perms,
                data: Vec::new(),
            })
            .collect();
        let mut dyna_imports = Vec::with_capacity(self.pending_dyna_imports.len());
        for (imp_line, need_idx, symbol, abi_fingerprint, slot_expr) in self.pending_dyna_imports {
            if need_idx as usize >= self.dyna_needs.len() {
                return Err(AsmError {
                    line: imp_line,
                    message: format!(
                        ".dyna_import need_idx {need_idx} out of range ({} needs declared)",
                        self.dyna_needs.len()
                    ),
                });
            }
            let slot_addr = on_line(
                slot_expr
                    .value(&self.symbols, &equs)
                    .and_then(|v| fit(v, Width::W27)),
                imp_line,
            )?;
            let Some((slot_seg_idx, seg)) = segments.iter().enumerate().find(|(_, seg)| {
                seg.address <= slot_addr
                    && i128::from(slot_addr) + 27
                        <= i128::from(seg.address) + i128::from(seg.memory_size)
            }) else {
                return Err(AsmError {
                    line: imp_line,
                    message: format!(
                        ".dyna_import '{symbol}' slot address {slot_addr} is outside all segments"
                    ),
                });
            };
            if !seg.perms.write {
                return Err(AsmError {
                    line: imp_line,
                    message: format!(
                        ".dyna_import '{symbol}' slot at {slot_addr} must reside in an RW segment"
                    ),
                });
            }
            dyna_imports.push(DynaImport {
                need_idx,
                symbol,
                abi_fingerprint,
                slot_seg_idx: slot_seg_idx as u32,
                slot_offset: slot_addr - seg.address,
            });
        }
        let permissions = PermissionManifest::new(self.perms).map_err(|message| AsmError {
            line: entry_line,
            message,
        })?;
        let meta = if !permissions.is_empty() && self.meta.is_none() {
            Some(PackageMeta::default_unnamed())
        } else {
            self.meta
        };
        let mut program = TefProgram {
            entry,
            segments,
            meta,
            permissions,
            dyna_needs: self.dyna_needs,
            dyna_imports,
        };
        // Validate the layout before allocating initialized data, especially .zero.
        program.validate().map_err(|error| {
            let line = match error {
                TefError::InvalidMemorySize { segment, .. }
                | TefError::OverlappingSegments { segment, .. } => self.segments[segment].line,
                _ => entry_line,
            };
            AsmError {
                line,
                message: error.to_string(),
            }
        })?;
        for (segment, output) in self.segments.into_iter().zip(&mut program.segments) {
            for (line, item) in segment.items {
                on_line(item.emit(&mut output.data, &self.symbols, &equs), line)?;
            }
        }
        Ok(program)
    }
}

pub fn assemble(source: &str) -> Result<TefProgram, AsmError> {
    assemble_with_map(source).map(|(program, _)| program)
}

pub fn assemble_with_map(source: &str) -> Result<(TefProgram, String), AsmError> {
    let mut layout = Layout::default();
    let mut last_line = 1;
    for (index, source_line) in source.lines().enumerate() {
        last_line = index + 1;
        on_line(layout.read_line(source_line, last_line), last_line)?;
    }
    let map = layout.format_map();
    let program = layout.emit(last_line)?;
    Ok((program, map))
}

pub fn assemble_to_bytes(source: &str) -> Result<Vec<u8>, AsmError> {
    let program = assemble(source)?;
    on_line(program.to_bytes().map_err(|error| error.to_string()), 1)
}

pub fn assemble_to_bytes_with_map(source: &str) -> Result<(Vec<u8>, String), AsmError> {
    let (program, map) = assemble_with_map(source)?;
    let bytes = on_line(program.to_bytes().map_err(|error| error.to_string()), 1)?;
    Ok((bytes, map))
}
