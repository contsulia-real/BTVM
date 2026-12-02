//! Two-pass assembler for TASM.

use std::collections::{HashMap, HashSet};
use std::fmt;

use btvm::btf::FloatFormat::{Float27, Float54};
use btvm::core::{decode_balanced_int, encode_balanced_i64, Trit, Width, H, M};
use btvm::isa::{
    encode_instruction, AddrDesc, Instruction, InstructionMode, Opcode, OpcodeGroup, OpcodeSpec,
    Operand, OperandKind, QtyDesc, TargetDesc, OPCODE_SPECS,
};
use btvm::memory::Permissions;
use btvm::tef::{TefError, TefProgram, TefSegment};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AsmError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for AsmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for AsmError {}

type Checked<T> = Result<T, String>;

fn on_line<T>(result: Checked<T>, line: usize) -> Result<T, AsmError> {
    result.map_err(|message| AsmError { line, message })
}

fn reserved(name: &str) -> bool {
    matches!(
        name,
        "FP" | "fp9"
            | "fp27"
            | "PC"
            | "next"
            | "abs9"
            | "abs27"
            | "rel"
            | "rel9"
            | "rel27"
            | "q9"
            | "q27"
    )
}

fn identifier(input: &str) -> &str {
    if !input.starts_with(|c: char| c == '_' || c.is_alphabetic()) {
        return "";
    }
    input
        .split(|c: char| c != '_' && !c.is_alphanumeric())
        .next()
        .unwrap()
}

fn check_name(name: &str) -> Checked<()> {
    if name.is_empty() || identifier(name) != name {
        return Err(format!("invalid name '{name}'"));
    }
    if reserved(name) {
        return Err(format!("'{name}' is a reserved keyword"));
    }
    Ok(())
}

fn parse_trit(byte: u8) -> Option<Trit> {
    match byte {
        b'-' => Some(-1),
        b'0' => Some(0),
        b'+' => Some(1),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum Symbol {
    Label(i64),
    Constant(i128),
    DeferredEqu(usize),
}

type Symbols<'a> = HashMap<&'a str, Symbol>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operator {
    Open,
    Positive,
    Negative,
    Add,
    Subtract,
}

enum Term<'a> {
    Number(i128),
    Label(&'a str),
    Equ(usize),
    Op(Operator),
}

enum Expr<'a> {
    Constant(i128),
    Deferred(Vec<Term<'a>>),
}

enum Adjustment {
    None,
    RegisterOffset,
    RelativeTo(i64),
}

const OVERFLOW: &str = "expression is outside the i128 integer range";

// Consume the maximal literal before interpreting any following operator.
fn number(input: &str, negative: bool) -> Checked<(i128, &str)> {
    if let Some(digits) = input.strip_prefix("0t") {
        let len = digits
            .bytes()
            .take_while(|&b| parse_trit(b).is_some())
            .count();
        if len == 0 {
            return Err("0t must be followed by one or more trits".into());
        }
        let mut trits: Vec<_> = digits[..len].bytes().rev().filter_map(parse_trit).collect();
        if negative {
            for trit in &mut trits {
                *trit = -*trit;
            }
        }
        let value = decode_balanced_int(&trits).map_err(|_| OVERFLOW)?;
        Ok((value, &digits[len..]))
    } else {
        let len = input.bytes().take_while(u8::is_ascii_digit).count();
        let digits = &input[..len];
        let value = if negative {
            format!("-{digits}").parse()
        } else {
            digits.parse()
        }
        .map_err(|_| OVERFLOW)?;
        Ok((value, &input[len..]))
    }
}

impl<'a> Expr<'a> {
    fn parse(input: &'a str, symbols: &Symbols<'a>) -> Checked<Self> {
        Self::parse_adjusted(input, symbols, Adjustment::None)
    }

    fn parse_adjusted(
        mut input: &'a str,
        symbols: &Symbols<'a>,
        adjustment: Adjustment,
    ) -> Checked<Self> {
        // Postfix terms let both passes handle long expressions without recursion.
        let mut terms = Vec::new();
        let mut operators = Vec::new();
        let mut expect_value = !matches!(adjustment, Adjustment::RegisterOffset);
        if !expect_value {
            terms.push(Term::Number(0));
        }
        let mut depends_on_label = false;
        loop {
            input = input.trim_start();
            let Some(&first) = input.as_bytes().first() else {
                break;
            };
            if expect_value {
                let op = match first {
                    b'(' => Some(Operator::Open),
                    b'+' => Some(Operator::Positive),
                    b'-' => Some(Operator::Negative),
                    _ => None,
                };
                if let Some(op) = op {
                    operators.push(op);
                    input = &input[1..];
                    continue;
                }
                if first.is_ascii_digit() {
                    // Parse a directly negated literal with its sign so i128::MIN fits.
                    let negative = operators.last() == Some(&Operator::Negative);
                    if negative {
                        operators.pop();
                    }
                    let (value, rest) = number(input, negative)?;
                    terms.push(Term::Number(value));
                    input = rest;
                } else {
                    let name = identifier(input);
                    if name.is_empty() {
                        return Err(
                            "expected an integer, symbol, or parenthesized expression".into()
                        );
                    }
                    if reserved(name) {
                        return Err(format!("'{name}' is not allowed in an ordinary expression"));
                    }
                    let term = match symbols.get(name) {
                        Some(Symbol::Constant(value)) => Term::Number(*value),
                        Some(Symbol::DeferredEqu(index)) => {
                            depends_on_label = true;
                            Term::Equ(*index)
                        }
                        _ => {
                            depends_on_label = true;
                            Term::Label(name)
                        }
                    };
                    terms.push(term);
                    input = &input[name.len()..];
                }
                expect_value = false;
            } else {
                if !matches!(first, b'+' | b'-' | b')') {
                    return Err(format!("unexpected text in expression: '{input}'"));
                }
                while let Some(op) = operators.pop_if(|op| *op != Operator::Open) {
                    terms.push(Term::Op(op));
                }
                if first == b')' {
                    if operators.pop().is_none() {
                        return Err("unmatched ')' in expression".into());
                    }
                } else {
                    operators.push(if first == b'+' {
                        Operator::Add
                    } else {
                        Operator::Subtract
                    });
                    expect_value = true;
                }
                input = &input[1..];
            }
        }
        if expect_value {
            return Err("expected a value in expression".into());
        }
        for op in operators.into_iter().rev() {
            if op == Operator::Open {
                return Err("unclosed '(' in expression".into());
            }
            terms.push(Term::Op(op));
        }
        match adjustment {
            Adjustment::None | Adjustment::RegisterOffset => {}
            Adjustment::RelativeTo(pc) => {
                terms.push(Term::Number(pc.into()));
                terms.push(Term::Op(Operator::Subtract));
            }
        }
        if depends_on_label {
            Ok(Self::Deferred(terms))
        } else {
            Ok(Self::Constant(eval(&terms, symbols, &[])?))
        }
    }

    fn value(&self, symbols: &Symbols<'a>, equs: &[Option<i128>]) -> Checked<i128> {
        match self {
            Self::Constant(value) => Ok(*value),
            Self::Deferred(terms) => eval(terms, symbols, equs),
        }
    }

    fn equ_references(&self) -> impl Iterator<Item = usize> + '_ {
        let terms: &[Term<'_>] = match self {
            Self::Constant(_) => &[],
            Self::Deferred(terms) => terms,
        };
        terms.iter().filter_map(|term| match *term {
            Term::Equ(index) => Some(index),
            _ => None,
        })
    }
}

fn eval(terms: &[Term<'_>], symbols: &Symbols<'_>, equs: &[Option<i128>]) -> Checked<i128> {
    let mut stack: Vec<i128> = Vec::new();
    for term in terms {
        let value = match *term {
            Term::Number(value) => value,
            Term::Equ(index) => equs[index].expect("equ dependency already evaluated"),
            Term::Label(name) => match symbols.get(name) {
                Some(Symbol::Label(address)) => i128::from(*address),
                Some(_) => return Err(format!(".equ '{name}' must be defined before use")),
                None => return Err(format!("undefined symbol '{name}'")),
            },
            Term::Op(op) => {
                let right = stack.pop().unwrap();
                match op {
                    Operator::Positive => Some(right),
                    Operator::Negative => right.checked_neg(),
                    Operator::Add => stack.pop().unwrap().checked_add(right),
                    Operator::Subtract => stack.pop().unwrap().checked_sub(right),
                    Operator::Open => unreachable!(),
                }
                .ok_or(OVERFLOW)?
            }
        };
        stack.push(value);
    }
    Ok(stack[0])
}

fn fit(value: i128, width: Width) -> Checked<i64> {
    let bound = i128::from(width.half_bound());
    if !(-bound..=bound).contains(&value) {
        return Err(format!(
            "{value} is outside the {}T integer range",
            width.trits()
        ));
    }
    Ok(value as i64)
}

struct Field<'a> {
    expr: Expr<'a>,
    width: Width,
}

impl<'a> Field<'a> {
    fn new(expr: Expr<'a>, width: Option<Width>) -> Self {
        let short_bound = i128::from(Width::W9.half_bound());
        let width = width.unwrap_or_else(|| match expr {
            Expr::Constant(value) if (-short_bound..=short_bound).contains(&value) => Width::W9,
            _ => Width::W27,
        });
        Self { expr, width }
    }

    fn value(&self, symbols: &Symbols<'a>, equs: &[Option<i128>]) -> Checked<i64> {
        fit(self.expr.value(symbols, equs)?, self.width)
    }
}

fn unwrap_pair(input: &str, open: char, close: char) -> Option<&str> {
    Some(input.strip_prefix(open)?.strip_suffix(close)?.trim())
}

#[derive(Clone, Copy)]
enum AddressBase {
    Absolute,
    Pc,
    Fp,
}

struct Address<'a> {
    field: Field<'a>,
    base: AddressBase,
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

    fn parse(input: &'a str, indirect: bool, pc: i64, symbols: &Symbols<'a>) -> Checked<Self> {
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

enum OperandPlan<'a> {
    Addr(Address<'a>),
    Target(Address<'a>),
    Next,
    Quantity(Field<'a>),
    MemoryQuantity(Address<'a>),
    Immediate(Field<'a>),
}

impl<'a> OperandPlan<'a> {
    fn parse(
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

    fn resolve(&self, value: &impl Fn(&Field<'a>) -> Checked<i64>) -> Checked<Operand> {
        let address = |addr: &Address<'a>| value(&addr.field).map(|v| addr.descriptor(v));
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

struct InstructionPlan<'a> {
    spec: &'static OpcodeSpec,
    mode: InstructionMode,
    operands: Vec<OperandPlan<'a>>,
}

impl<'a> InstructionPlan<'a> {
    fn parse(command: &str, input: &'a str, pc: i64, symbols: &Symbols<'a>) -> Checked<Self> {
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

    fn encode(&self, value: impl Fn(&Field<'a>) -> Checked<i64>) -> Checked<Vec<Trit>> {
        let operands = self
            .operands
            .iter()
            .map(|operand| operand.resolve(&value))
            .collect::<Checked<_>>()?;
        Ok(encode_instruction(&Instruction {
            opcode: self.spec.opcode,
            mode: self.mode,
            operands,
        }))
    }
}

fn arguments(input: &str, count: usize) -> Checked<Vec<&str>> {
    if count == 0 && input.is_empty() {
        return Ok(Vec::new());
    }
    let args: Vec<_> = input.split(',').map(str::trim).collect();
    if args.len() != count || args.iter().any(|arg| arg.is_empty()) {
        return Err(format!("expected {count} comma-separated operand(s)"));
    }
    Ok(args)
}

fn permissions(input: &str) -> Checked<Permissions> {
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

fn count<'a>(input: &'a str, symbols: &Symbols<'a>, equs: &mut Equs<'a>) -> Checked<i64> {
    let value = equs.layout_value(&Expr::parse(input, symbols)?, symbols)?;
    if !(0..=i128::from(M)).contains(&value) {
        return Err(format!("length {value} is outside 0..={M}"));
    }
    Ok(value as i64)
}

fn split_comment(line: &str) -> (&str, Option<&str>) {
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

fn parse_source_comment(
    comment: &str,
    current_file: &mut Option<String>,
    current_line: &mut Option<u32>,
) {
    let trimmed = comment.trim();
    if let Some(rest) = trimmed.strip_prefix("line ") {
        if current_file.is_some() {
            if let Ok(ln) = rest.trim().parse::<u32>() {
                if ln > 0 {
                    *current_line = Some(ln);
                }
            }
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
        {
            if let Ok(ln) = line_str.parse::<u32>() {
                if ln > 0 {
                    *current_file = Some(file.to_string());
                    *current_line = Some(ln);
                }
            }
        }
    }
}

fn utf8_literal(input: &str) -> Checked<String> {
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
    exec_labels: Vec<(i64, String)>,
    source_lines: Vec<(i64, String, u32)>,
    current_file: Option<String>,
    current_line: Option<u32>,
    last_recorded_src: Option<(String, u32)>,
}

impl<'a> Layout<'a> {
    fn read_line(&mut self, source: &'a str, line: usize) -> Checked<()> {
        let (code, comment) = split_comment(source);
        if let Some(comment) = comment {
            parse_source_comment(comment, &mut self.current_file, &mut self.current_line);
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
                        return Err(format!("unknown directive '{directive}'"))
                    }
                    _ => {
                        let pc = segment.address + segment.size;
                        let is_exec = segment.perms.exec;
                        let instruction = InstructionPlan::parse(command, args, pc, &self.symbols)?;
                        // All field widths are fixed. Encoding zeroes gives the exact length.
                        let size = instruction.encode(|_| Ok(0))?.len() as i64;
                        if is_exec {
                            if let (Some(file), Some(ln)) = (&self.current_file, self.current_line)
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
        let mut program = TefProgram {
            entry,
            segments: self
                .segments
                .iter()
                .map(|segment| TefSegment {
                    address: segment.address,
                    memory_size: segment.size,
                    perms: segment.perms,
                    data: Vec::new(),
                })
                .collect(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use btvm::core::decode_balanced_i64;
    use btvm::isa::{decode_instruction, Opcode};
    use btvm::vm::ExecState;

    fn code(source: &str) -> Result<TefProgram, AsmError> {
        assemble(&format!(".entry 100\n.segment code, 100, x\n{source}"))
    }

    fn instructions(data: &[Trit]) -> Vec<Instruction> {
        let mut cursor = 0;
        let mut result = Vec::new();
        while cursor < data.len() {
            let (instruction, _) = decode_instruction(&mut |width| -> Result<_, ()> {
                let field = data.get(cursor..cursor + width).ok_or(())?;
                cursor += width;
                Ok(field.to_vec())
            })
            .unwrap();
            result.push(instruction);
        }
        result
    }

    #[test]
    fn specification_examples_execute() {
        let spec = include_str!("../../../docs/BTVM-Specification.md");
        let (_, section) = spec.split_once("### 9.6 ").unwrap();
        let (section, _) = section.split_once("## 10. ").unwrap();
        let examples: Vec<_> = section
            .split("```asm")
            .skip(1)
            .map(|block| block.split_once("```").unwrap().0.trim())
            .collect();
        let [addition, loop_example] = examples.as_slice() else {
            panic!("expected both TASM examples");
        };
        let mut vm = assemble(addition).unwrap().load_vm().unwrap();
        assert_eq!(vm.run().to_trit(), 0);
        assert_eq!(
            decode_balanced_i64(&vm.inspect_memory(1054, 27).unwrap()),
            Ok(12)
        );
        assert_eq!(vm.fault(), None);

        let mut vm = assemble(loop_example).unwrap().load_vm().unwrap();
        assert_eq!(vm.step(), ExecState::Running);
        let loop_pc = vm.pc();
        for expected in (0..10).rev() {
            assert_eq!(vm.pc(), loop_pc);
            assert_eq!(vm.step(), ExecState::Running);
            assert_eq!(
                decode_balanced_i64(&vm.inspect_memory(2000, 27).unwrap()),
                Ok(expected)
            );
            assert_eq!(vm.step(), ExecState::Running);
        }
        assert_ne!(vm.pc(), loop_pc);
        assert_eq!(vm.step().to_trit(), 0);
        assert_eq!(vm.fault(), None);
    }

    #[test]
    fn literals_expressions_and_raw_trits_use_their_respective_orders() {
        let program = code(
            r#"
.equ Base, +((4 - 1) - -10)
.equ base, -170141183460469231731687303715884105728
数字: .trit -(Base - (12 + 2)) ; UTF-8 label and comment
.triplet Base
.tryte 0t+-
.word 0t+- + 1
.word (0t+-)+1
.word base - base + 数字
.trits "+-"
.trits ""
.zero (2 + 1)
.reserve 2
"#,
        )
        .unwrap();
        let segment = &program.segments[0];
        let mut rest = segment.data.as_slice();
        for (width, expected) in [(1, 1), (3, 13), (9, 2), (27, 3), (27, 3), (27, 100)] {
            let (field, tail) = rest.split_at(width);
            assert_eq!(decode_balanced_i64(field), Ok(expected));
            rest = tail;
        }
        assert_eq!(rest, [1, -1, 0, 0, 0]);
        assert_eq!(decode_balanced_i64(&rest[..2]), Ok(-2));
        assert_eq!(segment.memory_size, segment.data.len() as i64 + 2);
    }

    #[test]
    fn address_forms_and_shortest_widths_use_mathematical_pc_offsets() {
        use AddrDesc::*;
        let cases = [
            ("JMP 0t+-", Absolute9(2)),
            ("JMP 9841", Absolute9(9841)),
            ("JMP 9842", Absolute27(9842)),
            ("JMP abs9(-9841)", Absolute9(-9841)),
            ("JMP abs27(2)", Absolute27(2)),
            ("JMP [abs9(2)]", IndirectAbsolute9(2)),
            ("JMP [abs27(2)]", IndirectAbsolute27(2)),
            ("JMP PC", PcRelative9(0)),
            ("JMP PC+9842", PcRelative27(9842)),
            ("JMP PC-2+3", PcRelative9(1)),
            ("JMP [PC - (4 - 1)]", IndirectPcRelative9(-3)),
            ("JMP rel(9941)", PcRelative9(9841)),
            ("JMP rel(9942)", PcRelative27(9842)),
            ("JMP [rel(-9741)]", IndirectPcRelative9(-9841)),
            ("JMP rel9(100)", PcRelative9(100)),
            ("JMP rel27(100)", PcRelative27(100)),
            ("JMP [rel27(-100)]", IndirectPcRelative27(-100)),
        ];
        for (source, expected) in cases {
            let program = code(source).unwrap();
            assert_eq!(
                instructions(&program.segments[0].data)[0].operands,
                [Operand::Target(TargetDesc::Addr(expected))],
                "{source}"
            );
        }
        let program = code(
            "SHL [abs9(2)], [[rel27(-2)]], -1, 0\n\
             FILL.1 [PC], -1, q9(2)\n\
             FILL.3 [[PC-3]], 13, q27(2)\n\
             FILL.9 [[10]], 9841, 9842\n\
             COPY [0], [1], [abs27(10)]\n\
             COPY [0], [1], [[abs27(10)]]\n\
             BR3 [0], next, rel9(2), [3]",
        )
        .unwrap();
        let decoded = instructions(&program.segments[0].data);
        assert_eq!(decoded[0].mode, InstructionMode::Int(Width::W27));
        assert_eq!(
            decoded[0].operands,
            [
                Operand::Addr(Absolute9(2)),
                Operand::Addr(IndirectPcRelative27(-2)),
                Operand::Quantity(QtyDesc::Imm9(-1)),
                Operand::Quantity(QtyDesc::Imm9(0)),
            ]
        );
        assert_eq!(decoded[1].operands[2], Operand::Quantity(QtyDesc::Imm9(2)));
        assert_eq!(decoded[2].operands[2], Operand::Quantity(QtyDesc::Imm27(2)));
        assert_eq!(
            decoded[3].operands[2],
            Operand::Quantity(QtyDesc::Imm27(9842))
        );
        assert_eq!(
            decoded[4].operands[2],
            Operand::Quantity(QtyDesc::Indirect(Absolute27(10)))
        );
        assert_eq!(
            decoded[5].operands[2],
            Operand::Quantity(QtyDesc::Indirect(IndirectAbsolute27(10)))
        );
        assert_eq!(decoded[6].operands[1], Operand::Target(TargetDesc::Next));
    }

    #[test]
    fn pc_offsets_use_left_associative_addition_and_subtraction() {
        for (offset, expected) in [
            ("PC", 0),
            ("PC - 27", -27),
            ("PC - (10 + 5)", -15),
            ("PC - 10 - 5", -15),
            ("PC - 10 + 5", -5),
            ("PC + 10 - 5", 5),
            ("PC - -5", 5),
        ] {
            let program = code(&format!("FILL.1 [{offset}], 0, 1")).unwrap();
            let first = &instructions(&program.segments[0].data)[0];
            assert_eq!(
                first.operands[0],
                Operand::Addr(AddrDesc::PcRelative9(expected)),
                "{offset}"
            );
        }
    }

    #[test]
    fn labels_and_equ_chains_keep_widths_fixed_in_both_directions() {
        let program = assemble(
            r#"
.entry start
.equ base, 100
.equ adjustment, 1+2
.equ alias, forward - 3
.equ nested, alias + adjustment
.segment code, base, x
start: JMP forward
       JMP start
       FILL.1 [nested], 1, q9(nested - start)
       FILL.1 [PC+start-base], 1, nested - start
       JMP rel(nested)
       JMP [abs9(start)]
forward: HALT
.equ back, forward
.equ span, back - start
.segment second, base + 1000, xr
       FILL.1 [PC-span], 0, back - back
       JMP rel27(start)
       HALT
"#,
        )
        .unwrap();
        use AddrDesc::*;
        let decoded = instructions(&program.segments[0].data);
        assert_eq!(
            decoded[0].operands,
            [Operand::Target(TargetDesc::Addr(Absolute27(332)))]
        );
        assert_eq!(
            decoded[1].operands,
            [Operand::Target(TargetDesc::Addr(Absolute27(100)))]
        );
        assert_eq!(decoded[2].operands[0], Operand::Addr(Absolute27(332)));
        assert_eq!(
            decoded[2].operands[2],
            Operand::Quantity(QtyDesc::Imm9(232))
        );
        assert_eq!(decoded[3].operands[0], Operand::Addr(PcRelative27(0)));
        assert_eq!(
            decoded[3].operands[2],
            Operand::Quantity(QtyDesc::Imm27(232))
        );
        assert_eq!(
            decoded[4].operands,
            [Operand::Target(TargetDesc::Addr(PcRelative27(52)))]
        );
        assert_eq!(
            decoded[5].operands,
            [Operand::Target(TargetDesc::Addr(IndirectAbsolute9(100)))]
        );
        assert_eq!(decoded[6].opcode, Opcode::HALT);

        let decoded = instructions(&program.segments[1].data);
        assert_eq!(decoded[0].operands[0], Operand::Addr(PcRelative27(-232)));
        assert_eq!(decoded[0].operands[2], Operand::Quantity(QtyDesc::Imm27(0)));
        assert_eq!(
            decoded[1].operands,
            [Operand::Target(TargetDesc::Addr(PcRelative27(100)))]
        );
    }

    #[test]
    fn determined_labels_and_equ_chains_can_define_layout() {
        let program = assemble(
            r#"
.entry start
.equ a_later_value, reserved_end
.equ code_len, end_code - start
.equ len, code_len
.segment code, 100, rx
start: NOP
       HALT
end_code:
.equ twice, len + (end_code - start)
.segment data, end_code + len, rw
data_start: .zero end_code - start
data_end: .reserve twice - (data_end - data_start)
reserved_end:
.segment checks, reserved_end, x
JMP len
FILL.1 [PC - len + 2], 0, len
"#,
        )
        .unwrap();
        assert_eq!(program.segments[1].address, 124);
        assert_eq!(program.segments[1].data, [0; 12]);
        assert_eq!(program.segments[1].memory_size, 24);
        assert_eq!(program.segments[2].address, 148);
        let decoded = instructions(&program.segments[2].data);
        assert_eq!(
            decoded[0].operands,
            [Operand::Target(TargetDesc::Addr(AddrDesc::Absolute27(12)))]
        );
        assert_eq!(
            decoded[1].operands[0],
            Operand::Addr(AddrDesc::PcRelative27(-10))
        );
        assert_eq!(
            decoded[1].operands[2],
            Operand::Quantity(QtyDesc::Imm27(12))
        );
    }

    #[test]
    fn reserve_allows_labels_and_accumulates_with_no_initialized_data() {
        let program = code(
            "HALT\n.equ size, 3\n\
             .segment tail, 0, wr\n\
             .word middle + end\n.zero size\n.reserve size\n\
             middle: .reserve (size + 1)\n\
             end: .reserve 0",
        )
        .unwrap();
        let segment = &program.segments[1];
        assert_eq!(segment.address, 0);
        assert_eq!(segment.memory_size, 37);
        assert_eq!(segment.data.len(), 30);
        assert_eq!(decode_balanced_i64(&segment.data[..27]), Ok(70));
        assert_eq!(&segment.data[27..], [0; 3]);
    }

    #[test]
    fn rejects_invalid_operands_directives_and_field_overflow_with_line_numbers() {
        let invalid = [
            ("FILL.27 [a], PC, 1", "ordinary expression"),
            ("FILL.27 [10+PC], 0, 1", "ordinary expression"),
            ("FILL.27 [PC + PC], 0, 1", "ordinary expression"),
            (".equ x, PC", "ordinary expression"),
            ("JMP abs27(PC)", "ordinary expression"),
            ("JMP (PC)", "ordinary expression"),
            ("JMP PC+(1+PC)", "ordinary expression"),
            ("JMP PC 1", "expected PC"),
            ("JMP [[0]]", "expected an integer"),
            ("JMP next", "conditional branch"),
            ("JAL [0], next", "conditional branch"),
            ("SPAWN [0], next, [0]", "conditional branch"),
            ("JMP [next]", "ordinary expression"),
            ("FILL [next], 0, 1", "ordinary expression"),
            ("FILL [0], 0, next", "ordinary expression"),
            ("FILL r[0], 0, 1", "bracketed"),
            ("FILL [0], 0", "3 comma-separated"),
            ("HALT.27", "does not take a width"),
            ("TRAP.1 0", "does not take a width"),
            ("COPY.3 [0], [1], 1", "does not take a width"),
            ("YIELD.27", "does not take a width"),
            ("ADD.03 [0], [1], [2], 1", "invalid width"),
            ("halt", "unknown instruction"),
            ("HALT NOP", "0 comma-separated"),
            (".word 0t+-+1", "unexpected text"),
            (".word 0t", "one or more trits"),
            (".word 0t1", "one or more trits"),
            (".word 0t+xyz", "unexpected text"),
            (".word (1+2", "unclosed"),
            (".word 1+2)", "unmatched"),
            (".word 1 +", "expected a value"),
            (".trits \"0+ \"", "accepts only"),
            (".trits 0", "quoted"),
            (".word 170141183460469231731687303715884105727+1", "i128"),
            (".trit 2", "1T integer range"),
            (".triplet -14", "3T integer range"),
            (".tryte 9842", "9T integer range"),
            (".word 3812798742494", "27T integer range"),
            ("FILL.1 [0], -2, 1", "1T integer range"),
            ("TRAP -3812798742494", "27T integer range"),
            ("JMP abs9(9842)", "9T integer range"),
            ("JMP rel9(-9842)", "9T integer range"),
            ("JMP rel27(3812798742494)", "27T integer range"),
            ("JMP rel(-3812798742493)", "27T integer range"),
            ("FILL [0], 0, q9(9842)", "9T integer range"),
            ("FILL [0], 0, q27(3812798742494)", "27T integer range"),
            (".zero -1", "length -1"),
            (".reserve -1", "length -1"),
            (".unknown", "unknown directive"),
            ("start: JMP missing", "undefined symbol"),
        ];
        for (source, text) in invalid {
            // A valid instruction keeps the segment nonempty for second-pass errors.
            let error = code(&format!("NOP\n{source}")).unwrap_err();
            assert_eq!(error.line, 4, "{source}: {error}");
            assert!(error.message.contains(text), "{source}: {error}");
            assert!(error.to_string().starts_with("line 4: "));
        }
    }

    #[test]
    fn enforces_symbol_declaration_and_layout_rules() {
        for keyword in [
            "FP", "fp9", "fp27", "PC", "next", "abs9", "abs27", "rel", "rel9", "rel27", "q9", "q27",
        ] {
            for source in [
                format!("{keyword}: HALT"),
                format!(".equ {keyword}, 1"),
                format!(".segment {keyword}, 0, r"),
            ] {
                let error = code(&source).unwrap_err();
                assert!(
                    error.message.contains("reserved keyword"),
                    "{source}: {error}"
                );
            }
        }
        for (source, text) in [
            ("JMP later\n.equ later, 100", "defined before use"),
            (
                ".equ alias, later\n.equ later, 100\nHALT",
                "defined before use",
            ),
            (".equ own, own\nHALT", "defined before use"),
            (".equ bad, missing\nHALT", "undefined symbol"),
            ("a: HALT\na: NOP", "duplicate symbol"),
            (".equ a, 0\na: HALT", "duplicate symbol"),
            ("a: HALT\n.equ a, 0", "duplicate symbol"),
            (".equ a, 0\n.equ a, 1", "duplicate symbol"),
            (
                ".equ c, forward\n.equ e, c-c\n.reserve e\nforward:",
                "layout expression",
            ),
            (
                ".equ c, forward\n.zero c\nforward: HALT",
                "layout expression",
            ),
            (
                ".equ c, forward\n.segment extra, c, r\nforward: HALT",
                "layout expression",
            ),
            (".zero forward\nforward: HALT", "layout expression"),
            (
                ".segment extra, forward, r\nforward: HALT",
                "layout expression",
            ),
            (".reserve forward\nforward: HALT", "layout expression"),
            ("HALT\n.segment code, 0, r", "duplicate segment name"),
            ("HALT\n.segment extra, 0, rr", "duplicate permission"),
            ("HALT\n.segment extra, 0, rz", "invalid permission"),
            ("HALT\n.segment extra, 0, R", "invalid permission"),
            ("HALT\n.segment extra, 0, ", "3 comma-separated"),
            (
                "HALT\n.segment extra, 0, r\n.trits \"\"",
                "invalid memory size",
            ),
            ("HALT\n.segment extra, 105, none\n.reserve 1", "overlaps"),
            (
                "HALT\n.segment extra, 3812798742493, r\n.reserve 2",
                "end of the address space",
            ),
            (".entry 100\nHALT", "declared once"),
        ] {
            let error = code(source).unwrap_err();
            assert!(error.message.contains(text), "{source}: {error}");
        }
        for initialized in ["HALT", ".trit 0", ".trits \"\"", ".zero 0"] {
            let source = format!(".reserve 0\nlabel: {initialized}");
            assert!(code(&source)
                .unwrap_err()
                .message
                .contains("after .reserve"));
        }
        assert!(assemble(".segment code, 0, x\nHALT")
            .unwrap_err()
            .message
            .contains(".entry"));
        assert!(assemble(".entry 0\nHALT")
            .unwrap_err()
            .message
            .contains("active segment"));
        assert!(assemble(".entry 0\n.segment code, 1, x\nHALT")
            .unwrap_err()
            .message
            .contains("unmapped"));
        assert!(assemble(".entry 0\n.segment code, 0, r\nHALT")
            .unwrap_err()
            .message
            .contains("not executable"));
        assert!(code(".equ pc, 100\nnextLabel: JMP abs9(pc)").is_ok());
        let program = code("HALT\n.segment far, -3812798742493, x\nJMP rel(3812798742493)");
        assert!(program.unwrap_err().message.contains("27T integer range"));
        assert!(code("HALT\n.segment far, 3812798742477, x\nJMP PC+100").is_ok());
    }

    #[test]
    fn assemble_with_map_captures_exec_labels_and_source_lines() {
        let src = "\
.entry 0
.segment code, 0, rx
; C:\\work\\app.tril:10
__fn_main:
__fn_main_bb0:
    ; line 12
    FILL.27 [buf], 1, 1
    ; line 15
    HALT
.segment data, 2000, rw
; ignored data comment.tril:99
buf: .reserve 27
";
        let (bytes, map) = assemble_to_bytes_with_map(src).unwrap();
        assert_eq!(bytes, assemble_to_bytes(src).unwrap());
        assert!(map.starts_with("# BTVM symbol map v1\n"), "{map}");
        assert!(map.contains("L 0 __fn_main\n"), "{map}");
        assert!(map.contains("L 0 __fn_main_bb0\n"), "{map}");
        assert!(!map.contains("buf"), "{map}");
        assert!(map.contains("S 0 C:\\work\\app.tril:12\n"), "{map}");
        assert!(map.contains("C:\\work\\app.tril:15\n"), "{map}");
        assert!(!map.contains("ignored data comment"), "{map}");
    }
}
