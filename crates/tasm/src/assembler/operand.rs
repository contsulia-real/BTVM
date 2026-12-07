use btvm::btf::FloatFormat::{Float27, Float54};
use btvm::core::{M, Trit, Width};
use btvm::isa::{
    AddrDesc, Instruction, InstructionMode, OPCODE_SPECS, Opcode, OpcodeGroup, OpcodeSpec, Operand,
    OperandKind, QtyDesc, TargetDesc, encode_instruction,
};
use btvm::memory::Permissions;

use super::Equs;
use super::expr::{Adjustment, Checked, Expr, Field, Symbols, identifier};

pub(super) fn unwrap_pair(input: &str, open: char, close: char) -> Option<&str> {
    Some(input.strip_prefix(open)?.strip_suffix(close)?.trim())
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum AddressBase {
    Absolute,
    Pc,
    Fp,
}

pub(crate) struct Address<'a> {
    pub(crate) field: Field<'a>,
    pub(crate) base: AddressBase,
    indirect: bool,
}

impl<'a> Address<'a> {
    fn parse_memory(input: &'a str, pc: i64, symbols: &Symbols<'a>) -> Checked<Self> {
        let inner = unwrap_pair(input, '[', ']').ok_or("expected a bracketed memory address")?;
        match unwrap_pair(inner, '[', ']') {
            Some(addr) => Self::parse(addr, true, pc, symbols),
            None => Self::parse(inner, false, pc, symbols),
        }
    }

    pub(super) fn parse(
        input: &'a str,
        indirect: bool,
        pc: i64,
        symbols: &Symbols<'a>,
    ) -> Checked<Self> {
        let keyword = identifier(input);
        let rest = input[keyword.len()..].trim_start();
        use AddressBase::*;
        let (expr, base, width) = match keyword {
            "PC" | "FP" => {
                if !rest.is_empty() && !rest.starts_with(['+', '-']) {
                    return Err(format!(
                        "expected {keyword}, {keyword}+expr, or {keyword}-expr"
                    ));
                }
                (
                    Expr::parse_adjusted(rest, symbols, Adjustment::RegisterOffset)?,
                    if keyword == "FP" { Fp } else { Pc },
                    None,
                )
            }
            "abs9" | "abs27" | "rel" | "rel9" | "rel27" | "fp9" | "fp27" => {
                let inner = unwrap_pair(rest, '(', ')')
                    .ok_or_else(|| format!("expected a parenthesized argument to '{keyword}'"))?;
                let (base, width) = match keyword {
                    "abs9" => (Absolute, Some(Width::W9)),
                    "abs27" => (Absolute, Some(Width::W27)),
                    "rel9" => (Pc, Some(Width::W9)),
                    "rel27" => (Pc, Some(Width::W27)),
                    "fp9" => (Fp, Some(Width::W9)),
                    "fp27" => (Fp, Some(Width::W27)),
                    "rel" => (Pc, None),
                    _ => unreachable!(),
                };
                let adjustment = if keyword == "rel" {
                    Adjustment::RelativeTo(pc)
                } else {
                    Adjustment::None
                };
                let expr = Expr::parse_adjusted(inner, symbols, adjustment)?;
                (expr, base, width)
            }
            _ => (Expr::parse(input, symbols)?, Absolute, None),
        };
        Ok(Self {
            field: Field::new(expr, width),
            base,
            indirect,
        })
    }

    fn descriptor(&self, value: i64) -> AddrDesc {
        use AddressBase::*;
        match (self.indirect, self.base, self.field.width == Width::W9) {
            (false, Fp, false) => AddrDesc::FpRelative27(value),
            (false, Fp, true) => AddrDesc::FpRelative9(value as i16),
            (true, Fp, false) => AddrDesc::IndirectFpRelative27(value),
            (true, Fp, true) => AddrDesc::IndirectFpRelative9(value as i16),
            (false, Absolute, false) => AddrDesc::Absolute27(value),
            (false, Absolute, true) => AddrDesc::Absolute9(value as i16),
            (false, Pc, false) => AddrDesc::PcRelative27(value),
            (false, Pc, true) => AddrDesc::PcRelative9(value as i16),
            (true, Absolute, false) => AddrDesc::IndirectAbsolute27(value),
            (true, Absolute, true) => AddrDesc::IndirectAbsolute9(value as i16),
            (true, Pc, false) => AddrDesc::IndirectPcRelative27(value),
            (true, Pc, true) => AddrDesc::IndirectPcRelative9(value as i16),
        }
    }
}

pub(crate) enum OperandPlan<'a> {
    Addr(Address<'a>),
    Target(Address<'a>),
    Next,
    Quantity(Field<'a>),
    MemoryQuantity(Address<'a>),
    Immediate(Field<'a>),
}

impl<'a> OperandPlan<'a> {
    pub(super) fn parse(
        input: &'a str,
        kind: OperandKind,
        mode: InstructionMode,
        pc: i64,
        symbols: &Symbols<'a>,
    ) -> Checked<Self> {
        Ok(match kind {
            OperandKind::Addr => Self::Addr(Address::parse_memory(input, pc, symbols)?),
            OperandKind::Target { allow_next } if input == "next" => {
                if !allow_next {
                    return Err("'next' is only allowed as a conditional branch target".into());
                }
                Self::Next
            }
            OperandKind::Target { .. } => {
                let target = match unwrap_pair(input, '[', ']') {
                    Some(inner) => Address::parse(inner, true, pc, symbols)?,
                    None => Address::parse(input, false, pc, symbols)?,
                };
                Self::Target(target)
            }
            OperandKind::Quantity if input.starts_with('[') => {
                Self::MemoryQuantity(Address::parse_memory(input, pc, symbols)?)
            }
            OperandKind::Quantity => {
                let keyword = identifier(input);
                let width = match keyword {
                    "q9" => Some(Width::W9),
                    "q27" => Some(Width::W27),
                    _ => None,
                };
                let expr = if width.is_some() {
                    unwrap_pair(input[keyword.len()..].trim_start(), '(', ')').ok_or_else(|| {
                        format!("expected a parenthesized argument to '{keyword}'")
                    })?
                } else {
                    input
                };
                Self::Quantity(Field::new(Expr::parse(expr, symbols)?, width))
            }
            OperandKind::ModeImmediate | OperandKind::WordImmediate => {
                let width = if kind == OperandKind::WordImmediate {
                    Width::W27
                } else if let InstructionMode::Int(width) = mode {
                    width
                } else {
                    unreachable!("integer width requested for a float mode")
                };
                Self::Immediate(Field::new(Expr::parse(input, symbols)?, Some(width)))
            }
        })
    }

    fn resolve(&self, value: &mut impl FnMut(&Field<'a>) -> Checked<i64>) -> Checked<Operand> {
        let mut address = |addr: &Address<'a>| value(&addr.field).map(|v| addr.descriptor(v));
        Ok(match self {
            Self::Addr(addr) => Operand::Addr(address(addr)?),
            Self::Target(addr) => Operand::Target(TargetDesc::Addr(address(addr)?)),
            Self::Next => Operand::Target(TargetDesc::Next),
            Self::Quantity(field) if field.width == Width::W9 => {
                Operand::Quantity(QtyDesc::Imm9(value(field)? as i16))
            }
            Self::Quantity(field) => Operand::Quantity(QtyDesc::Imm27(value(field)?)),
            Self::MemoryQuantity(addr) => Operand::Quantity(QtyDesc::Indirect(address(addr)?)),
            Self::Immediate(field) => Operand::Immediate(value(field)?),
        })
    }
}

pub(crate) struct InstructionPlan<'a> {
    pub(crate) spec: &'static OpcodeSpec,
    mode: InstructionMode,
    pub(crate) operands: Vec<OperandPlan<'a>>,
}

impl<'a> InstructionPlan<'a> {
    pub(crate) fn parse(
        command: &str,
        input: &'a str,
        pc: i64,
        symbols: &Symbols<'a>,
    ) -> Checked<Self> {
        let (mnemonic, suffix) = command
            .split_once('.')
            .map_or((command, None), |(name, mode)| (name, Some(mode)));
        let spec = OPCODE_SPECS
            .iter()
            .find(|spec| spec.mnemonic == mnemonic)
            .ok_or_else(|| format!("unknown instruction '{mnemonic}'"))?;
        let mode = if spec.opcode == Opcode::FCVT {
            InstructionMode::Float(match suffix {
                Some("27to54") => Float27,
                Some("54to27") => Float54,
                _ => return Err("FCVT requires .27to54 or .54to27".into()),
            })
        } else if spec.group == OpcodeGroup::Float {
            InstructionMode::Float(match suffix {
                None | Some("27") => Float27,
                Some("54") => Float54,
                Some(suffix) => return Err(format!("invalid float suffix '.{suffix}'")),
            })
        } else {
            if suffix.is_some() && !spec.has_width {
                return Err(format!("{mnemonic} does not take a width suffix"));
            }
            InstructionMode::Int(match suffix {
                None | Some("27") => Width::W27,
                Some("1") => Width::W1,
                Some("3") => Width::W3,
                Some("9") => Width::W9,
                Some(suffix) => return Err(format!("invalid width suffix '.{suffix}'")),
            })
        };
        let operands = arguments(input, spec.operands.len())?
            .into_iter()
            .zip(spec.operands)
            .map(|(input, &kind)| OperandPlan::parse(input, kind, mode, pc, symbols))
            .collect::<Checked<_>>()?;
        Ok(Self {
            spec,
            mode,
            operands,
        })
    }

    pub(crate) fn encode(
        &self,
        mut value: impl FnMut(&Field<'a>) -> Checked<i64>,
    ) -> Checked<Vec<Trit>> {
        let operands = self
            .operands
            .iter()
            .map(|operand| operand.resolve(&mut value))
            .collect::<Checked<_>>()?;
        Ok(encode_instruction(&Instruction {
            opcode: self.spec.opcode,
            mode: self.mode,
            operands,
        }))
    }

    pub(crate) fn encode_with_offsets(
        &self,
        mut resolve: impl FnMut(&Field<'a>, i64, AddressBase) -> Checked<i64>,
    ) -> Checked<Vec<Trit>> {
        let mut cur_off = 6i64 + if self.spec.subop.is_some() { 3 } else { 0 };
        let mut operands = Vec::with_capacity(self.operands.len());
        for plan in &self.operands {
            let (prefix_trits, op, total_trits) = match plan {
                OperandPlan::Next => (0, Operand::Target(TargetDesc::Next), 4),
                OperandPlan::Addr(addr) => {
                    let prefix = if addr.base == AddressBase::Fp { 4 } else { 2 };
                    let val = resolve(&addr.field, cur_off + prefix, addr.base)?;
                    let w = i64::from(addr.field.width.trits());
                    (prefix, Operand::Addr(addr.descriptor(val)), prefix + w)
                }
                OperandPlan::Target(addr) => {
                    let prefix = if addr.base == AddressBase::Fp { 4 } else { 2 };
                    let val = resolve(&addr.field, cur_off + prefix, addr.base)?;
                    let w = i64::from(addr.field.width.trits());
                    (
                        prefix,
                        Operand::Target(TargetDesc::Addr(addr.descriptor(val))),
                        prefix + w,
                    )
                }
                OperandPlan::Quantity(field) => {
                    let val = resolve(field, cur_off + 1, AddressBase::Absolute)?;
                    let w = i64::from(field.width.trits());
                    let q = if field.width == Width::W9 {
                        QtyDesc::Imm9(val as i16)
                    } else {
                        QtyDesc::Imm27(val)
                    };
                    (1, Operand::Quantity(q), 1 + w)
                }
                OperandPlan::MemoryQuantity(addr) => {
                    let prefix = 1 + if addr.base == AddressBase::Fp { 4 } else { 2 };
                    let val = resolve(&addr.field, cur_off + prefix, addr.base)?;
                    let w = i64::from(addr.field.width.trits());
                    (
                        prefix,
                        Operand::Quantity(QtyDesc::Indirect(addr.descriptor(val))),
                        prefix + w,
                    )
                }
                OperandPlan::Immediate(field) => {
                    let val = resolve(field, cur_off, AddressBase::Absolute)?;
                    let w = i64::from(field.width.trits());
                    (0, Operand::Immediate(val), w)
                }
            };
            let _ = prefix_trits;
            operands.push(op);
            cur_off += total_trits;
        }
        let encoded = encode_instruction(&Instruction {
            opcode: self.spec.opcode,
            mode: self.mode,
            operands,
        });
        debug_assert_eq!(encoded.len() as i64, cur_off);
        Ok(encoded)
    }
}

pub(crate) fn arguments(input: &str, count: usize) -> Checked<Vec<&str>> {
    if count == 0 && input.is_empty() {
        return Ok(Vec::new());
    }
    let args: Vec<_> = input.split(',').map(str::trim).collect();
    if args.len() != count || args.iter().any(|arg| arg.is_empty()) {
        return Err(format!("expected {count} comma-separated operand(s)"));
    }
    Ok(args)
}

pub(super) fn permissions(input: &str) -> Checked<Permissions> {
    let mut perms = Permissions::default();
    if input == "none" {
        return Ok(perms);
    }
    for ch in input.chars() {
        let bit = match ch {
            'r' => &mut perms.read,
            'w' => &mut perms.write,
            'x' => &mut perms.exec,
            _ => return Err(format!("invalid permission '{ch}'")),
        };
        if *bit {
            return Err(format!("duplicate permission '{ch}'"));
        }
        *bit = true;
    }
    Ok(perms)
}

pub(super) fn count<'a>(
    input: &'a str,
    symbols: &Symbols<'a>,
    equs: &mut Equs<'a>,
) -> Checked<i64> {
    let value = equs.layout_value(&Expr::parse(input, symbols)?, symbols)?;
    if !(0..=i128::from(M)).contains(&value) {
        return Err(format!("length {value} is outside 0..={M}"));
    }
    Ok(value as i64)
}

pub(crate) fn split_comment(line: &str) -> (&str, Option<&str>) {
    let mut quoted = false;
    let mut chars = line.char_indices();
    while let Some((i, ch)) = chars.next() {
        match ch {
            '\\' if quoted => {
                chars.next();
            }
            '"' => quoted = !quoted,
            ';' if !quoted => return (&line[..i], Some(&line[i + 1..])),
            _ => {}
        }
    }
    (line, None)
}

pub(crate) fn parse_source_comment(
    comment: &str,
    current_file: &mut Option<String>,
    current_line: &mut Option<u32>,
) {
    let trimmed = comment.trim();
    if let Some(rest) = trimmed.strip_prefix("line ") {
        if current_file.is_some()
            && let Ok(ln) = rest.trim().parse::<u32>()
            && ln > 0
        {
            *current_line = Some(ln);
        }
        return;
    }
    if let Some((file, line_str)) = trimmed.rsplit_once(':') {
        let file = file.trim();
        let line_str = line_str.trim();
        if !file.is_empty()
            && !line_str.is_empty()
            && line_str.chars().all(|c| c.is_ascii_digit())
            && (file.ends_with(".tril")
                || file.ends_with(".tasm")
                || file == "<input>"
                || !file.chars().any(char::is_whitespace))
            && let Ok(ln) = line_str.parse::<u32>()
            && ln > 0
        {
            *current_file = Some(file.to_string());
            *current_line = Some(ln);
        }
    }
}

pub(crate) fn parse_var_comment(comment: &str) -> Option<(String, i64, i64, bool, String)> {
    let trimmed = comment.trim().strip_prefix(';').unwrap_or(comment).trim();
    let rest = trimmed.strip_prefix("var ")?.trim_start();
    let mut parts = rest.split_whitespace();
    let name = parts.next()?.to_string();
    let fp_off: i64 = parts.next()?.parse().ok()?;
    let width_trits: i64 = parts.next()?.parse().ok()?;
    let indirect = match parts.next()? {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    let type_name = parts.next()?.to_string();
    if parts.next().is_some() || name.is_empty() || type_name.is_empty() || width_trits <= 0 {
        return None;
    }
    Some((name, fp_off, width_trits, indirect, type_name))
}

pub(crate) fn utf8_literal(input: &str) -> Checked<String> {
    let mut chars = input
        .strip_prefix('"')
        .ok_or("expected a quoted UTF-8 string")?
        .chars();
    let mut result = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if chars.as_str().trim().is_empty() => return Ok(result),
            '"' => return Err("unexpected text after UTF-8 string".into()),
            '\\' => result.push(match chars.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some('0') => '\0',
                Some(ch @ ('\\' | '"')) => ch,
                _ => return Err("invalid UTF-8 string escape".into()),
            }),
            _ => result.push(ch),
        }
    }
    Err("unterminated UTF-8 string".into())
}
