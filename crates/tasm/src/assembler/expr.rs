use std::collections::HashMap;
use std::fmt;

use btvm::core::{Trit, Width, decode_balanced_int};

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

pub(crate) type Checked<T> = Result<T, String>;

pub(crate) fn on_line<T>(result: Checked<T>, line: usize) -> Result<T, AsmError> {
    result.map_err(|message| AsmError { line, message })
}

pub(crate) fn reserved(name: &str) -> bool {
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

pub(crate) fn identifier(input: &str) -> &str {
    if !input.starts_with(|c: char| c == '_' || c.is_alphabetic()) {
        return "";
    }
    input
        .split(|c: char| c != '_' && !c.is_alphanumeric())
        .next()
        .unwrap()
}

pub(crate) fn check_name(name: &str) -> Checked<()> {
    if name.is_empty() || identifier(name) != name {
        return Err(format!("invalid name '{name}'"));
    }
    if reserved(name) {
        return Err(format!("'{name}' is a reserved keyword"));
    }
    Ok(())
}

pub(crate) fn parse_trit(byte: u8) -> Option<Trit> {
    match byte {
        b'-' => Some(-1),
        b'0' => Some(0),
        b'+' => Some(1),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Symbol {
    Label(i64),
    Constant(i128),
    DeferredEqu(usize),
}

pub(crate) type Symbols<'a> = HashMap<&'a str, Symbol>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operator {
    Open,
    Positive,
    Negative,
    Add,
    Subtract,
}

pub(crate) enum Term<'a> {
    Number(i128),
    Label(&'a str),
    Equ(usize),
    Op(Operator),
}

pub(crate) enum Expr<'a> {
    Constant(i128),
    Deferred(Vec<Term<'a>>),
}

pub(crate) enum Adjustment {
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
    pub(crate) fn parse(input: &'a str, symbols: &Symbols<'a>) -> Checked<Self> {
        Self::parse_adjusted(input, symbols, Adjustment::None)
    }

    pub(crate) fn parse_adjusted(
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

    pub(crate) fn value(&self, symbols: &Symbols<'a>, equs: &[Option<i128>]) -> Checked<i128> {
        match self {
            Self::Constant(value) => Ok(*value),
            Self::Deferred(terms) => eval(terms, symbols, equs),
        }
    }

    pub(super) fn equ_references(&self) -> impl Iterator<Item = usize> + '_ {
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

pub(crate) fn fit(value: i128, width: Width) -> Checked<i64> {
    let bound = i128::from(width.half_bound());
    if !(-bound..=bound).contains(&value) {
        return Err(format!(
            "{value} is outside the {}T integer range",
            width.trits()
        ));
    }
    Ok(value as i64)
}

pub(crate) struct Field<'a> {
    pub(crate) expr: Expr<'a>,
    pub(crate) width: Width,
}

impl<'a> Field<'a> {
    pub(crate) fn new(expr: Expr<'a>, width: Option<Width>) -> Self {
        let short_bound = i128::from(Width::W9.half_bound());
        let width = width.unwrap_or_else(|| match expr {
            Expr::Constant(value) if (-short_bound..=short_bound).contains(&value) => Width::W9,
            _ => Width::W27,
        });
        Self { expr, width }
    }

    pub(super) fn value(&self, symbols: &Symbols<'a>, equs: &[Option<i128>]) -> Checked<i64> {
        fit(self.expr.value(symbols, equs)?, self.width)
    }
}
