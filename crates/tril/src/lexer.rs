//! Context-aware lexer for Tril v0.1 (§2.1–§2.3).

use crate::diag::CompileError;
use crate::span::Span;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kw {
    Val,
    Var,
    Func,
    Struct,
    Enum,
    Interface,
    Extend,
    Match,
    If,
    Else,
    While,
    For,
    In,
    Loop,
    Break,
    Continue,
    Return,
    Use,
    Pub,
    Const,
    Move,
    Unsafe,
    Asm,
    True,
    False,
    Null,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    And,
    Or,
    Not,
    Xor,
    Is,
    IsNot,
    As,
    To,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TokenKind {
    Ident(String),
    IntLit(String),
    TritLit { raw: String, single_trit: bool },
    FloatLit(String),
    StringLit(String),
    StringInterpStart(String),
    StringInterpMid(String),
    StringInterpEnd(String),
    AsmBody(String),
    Kw(Kw),
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Colon,
    Semi,
    Dot,
    Ellipsis,
    Arrow,
    Question,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    Eq,
    EqEq,
    BangEq,
    Lt,
    Le,
    Gt,
    Ge,
    Bang,
    Tilde,
    Amp,
    Pipe,
    Caret,
    AmpAmp,
    PipePipe,
    Newline,
    Eof,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

fn keyword_of(ident: &str) -> Option<Kw> {
    match ident {
        "val" => Some(Kw::Val),
        "var" => Some(Kw::Var),
        "func" => Some(Kw::Func),
        "struct" => Some(Kw::Struct),
        "enum" => Some(Kw::Enum),
        "interface" => Some(Kw::Interface),
        "extend" => Some(Kw::Extend),
        "match" => Some(Kw::Match),
        "if" => Some(Kw::If),
        "else" => Some(Kw::Else),
        "while" => Some(Kw::While),
        "for" => Some(Kw::For),
        "in" => Some(Kw::In),
        "loop" => Some(Kw::Loop),
        "break" => Some(Kw::Break),
        "continue" => Some(Kw::Continue),
        "return" => Some(Kw::Return),
        "use" => Some(Kw::Use),
        "pub" => Some(Kw::Pub),
        "const" => Some(Kw::Const),
        "move" => Some(Kw::Move),
        "unsafe" => Some(Kw::Unsafe),
        "asm" => Some(Kw::Asm),
        "true" => Some(Kw::True),
        "false" => Some(Kw::False),
        "null" => Some(Kw::Null),
        "add" => Some(Kw::Add),
        "sub" => Some(Kw::Sub),
        "mul" => Some(Kw::Mul),
        "div" => Some(Kw::Div),
        "mod" => Some(Kw::Mod),
        "and" => Some(Kw::And),
        "or" => Some(Kw::Or),
        "not" => Some(Kw::Not),
        "xor" => Some(Kw::Xor),
        "is" => Some(Kw::Is),
        "is_not" => Some(Kw::IsNot),
        "as" => Some(Kw::As),
        "to" => Some(Kw::To),
        _ => None,
    }
}

struct InterpFrame {
    quote: u8,
    brace_depth: usize,
    start: usize,
    start_line: usize,
    start_col: usize,
}

#[allow(clippy::too_many_arguments)]
fn scan_string_segment(
    src: &str,
    quote: u8,
    continuing: bool,
    seg_start: usize,
    seg_line: usize,
    seg_col: usize,
    i: &mut usize,
    line: &mut usize,
    col: &mut usize,
    tokens: &mut Vec<Token>,
    interp_stack: &mut Vec<InterpFrame>,
) -> Result<(), CompileError> {
    let bytes = src.as_bytes();
    let advance_char = |idx: &mut usize, l: &mut usize, c: &mut usize| -> Option<char> {
        if *idx >= bytes.len() {
            return None;
        }
        let ch = src[*idx..].chars().next()?;
        *idx += ch.len_utf8();
        if ch == '\n' {
            *l += 1;
            *c = 1;
        } else {
            *c += 1;
        }
        Some(ch)
    };

    let mut value = String::new();
    while *i < bytes.len() {
        let ch = bytes[*i];
        if ch == b'\n' || ch == b'\r' {
            return Err(CompileError::new(
                Span::new(seg_start, *i, seg_line, seg_col),
                "unterminated string literal",
            ));
        }
        if ch == quote {
            advance_char(i, line, col);
            let kind = if continuing {
                TokenKind::StringInterpEnd(value)
            } else {
                TokenKind::StringLit(value)
            };
            tokens.push(Token {
                kind,
                span: Span::new(seg_start, *i, seg_line, seg_col),
            });
            return Ok(());
        }
        if ch == b'$' && bytes.get(*i + 1) == Some(&b'{') {
            advance_char(i, line, col);
            advance_char(i, line, col);
            let kind = if continuing {
                TokenKind::StringInterpMid(value)
            } else {
                TokenKind::StringInterpStart(value)
            };
            tokens.push(Token {
                kind,
                span: Span::new(seg_start, *i, seg_line, seg_col),
            });
            interp_stack.push(InterpFrame {
                quote,
                brace_depth: 0,
                start: seg_start,
                start_line: seg_line,
                start_col: seg_col,
            });
            return Ok(());
        }
        if ch == b'\\' {
            let esc_start = *i;
            let esc_line = *line;
            let esc_col = *col;
            advance_char(i, line, col);
            if *i >= bytes.len() {
                return Err(CompileError::new(
                    Span::new(esc_start, *i, esc_line, esc_col),
                    "incomplete escape sequence",
                ));
            }
            let esc = bytes[*i];
            advance_char(i, line, col);
            match esc {
                b'n' => value.push('\n'),
                b'r' => value.push('\r'),
                b't' => value.push('\t'),
                b'\\' => value.push('\\'),
                b'\'' => value.push('\''),
                b'"' => value.push('"'),
                b'$' => value.push('$'),
                b'0' => value.push('\0'),
                b'x' => {
                    if *i + 2 > bytes.len() {
                        return Err(CompileError::new(
                            Span::new(esc_start, *i, esc_line, esc_col),
                            "incomplete \\xNN hex escape",
                        ));
                    }
                    let hex = &src[*i..*i + 2];
                    let byte = u8::from_str_radix(hex, 16).map_err(|_| {
                        CompileError::new(
                            Span::new(esc_start, *i + 2, esc_line, esc_col),
                            format!("invalid \\xNN escape '\\x{hex}'"),
                        )
                    })?;
                    advance_char(i, line, col);
                    advance_char(i, line, col);
                    if byte >= 0x80 {
                        return Err(CompileError::new(
                            Span::new(esc_start, *i, esc_line, esc_col),
                            "\\xNN escape must be valid UTF-8 byte (< 0x80)",
                        ));
                    }
                    value.push(byte as char);
                }
                other => {
                    return Err(CompileError::new(
                        Span::new(esc_start, *i, esc_line, esc_col),
                        format!("invalid escape '\\{}'", other as char),
                    ));
                }
            }
        } else if let Some(ch) = advance_char(i, line, col) {
            value.push(ch);
        }
    }

    Err(CompileError::new(
        Span::new(seg_start, *i, seg_line, seg_col),
        "unterminated string literal",
    ))
}

pub fn tokenize(src: &str) -> Result<Vec<Token>, CompileError> {
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut col = 1usize;
    let mut tokens: Vec<Token> = Vec::new();
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut interp_stack: Vec<InterpFrame> = Vec::new();

    let advance_char = |idx: &mut usize, l: &mut usize, c: &mut usize| -> Option<char> {
        if *idx >= bytes.len() {
            return None;
        }
        let ch = src[*idx..].chars().next()?;
        *idx += ch.len_utf8();
        if ch == '\n' {
            *l += 1;
            *c = 1;
        } else {
            *c += 1;
        }
        Some(ch)
    };

    while i < bytes.len() {
        let start = i;
        let start_line = line;
        let start_col = col;
        let b = bytes[i];

        if b == b' ' || b == b'\t' || b == b'\r' {
            advance_char(&mut i, &mut line, &mut col);
            continue;
        }
        if b == b'\n' {
            advance_char(&mut i, &mut line, &mut col);
            if paren_depth == 0
                && bracket_depth == 0
                && interp_stack.is_empty()
                && !matches!(
                    tokens.last().map(|t| &t.kind),
                    None | Some(TokenKind::Newline)
                )
            {
                tokens.push(Token {
                    kind: TokenKind::Newline,
                    span: Span::new(start, i, start_line, start_col),
                });
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                advance_char(&mut i, &mut line, &mut col);
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            advance_char(&mut i, &mut line, &mut col);
            advance_char(&mut i, &mut line, &mut col);
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    advance_char(&mut i, &mut line, &mut col);
                    advance_char(&mut i, &mut line, &mut col);
                    closed = true;
                    break;
                }
                advance_char(&mut i, &mut line, &mut col);
            }
            if !closed {
                return Err(CompileError::new(
                    Span::new(start, i, start_line, start_col),
                    "unterminated block comment",
                ));
            }
            continue;
        }

        // String literal ('...' or "...") with optional `${expr}` interpolation
        if b == b'"' || b == b'\'' {
            let quote = b;
            advance_char(&mut i, &mut line, &mut col);
            scan_string_segment(
                src,
                quote,
                false,
                start,
                start_line,
                start_col,
                &mut i,
                &mut line,
                &mut col,
                &mut tokens,
                &mut interp_stack,
            )?;
            continue;
        }

        // Balanced ternary literal 0t[+-0]([+-0_]*[+-0])? (greedy longest match)
        if b == b'0' && bytes.get(i + 1) == Some(&b't') {
            i += 2;
            col += 2;
            let mut raw = String::new();
            let mut prev_underscore = false;
            while i < bytes.len() {
                let d = bytes[i];
                if matches!(d, b'+' | b'-' | b'0') {
                    raw.push(d as char);
                    prev_underscore = false;
                    i += 1;
                    col += 1;
                } else if d == b'_' {
                    if raw.is_empty() || prev_underscore {
                        return Err(CompileError::new(
                            Span::new(start, i + 1, start_line, start_col),
                            "invalid '_' placement in balanced ternary literal",
                        ));
                    }
                    prev_underscore = true;
                    i += 1;
                    col += 1;
                } else {
                    break;
                }
            }
            if raw.is_empty() || prev_underscore {
                return Err(CompileError::new(
                    Span::new(start, i, start_line, start_col),
                    "invalid balanced ternary literal",
                ));
            }
            let single_trit = raw.len() == 1;
            tokens.push(Token {
                kind: TokenKind::TritLit { raw, single_trit },
                span: Span::new(start, i, start_line, start_col),
            });
            continue;
        }

        // Decimal integer or float literal
        if b.is_ascii_digit() {
            let mut int_digits = String::new();
            let mut prev_underscore = false;
            while i < bytes.len() {
                let d = bytes[i];
                if d.is_ascii_digit() {
                    int_digits.push(d as char);
                    prev_underscore = false;
                    i += 1;
                    col += 1;
                } else if d == b'_' {
                    if prev_underscore {
                        return Err(CompileError::new(
                            Span::new(start, i + 1, start_line, start_col),
                            "consecutive '_' in number literal",
                        ));
                    }
                    prev_underscore = true;
                    i += 1;
                    col += 1;
                } else {
                    break;
                }
            }
            if prev_underscore {
                return Err(CompileError::new(
                    Span::new(start, i, start_line, start_col),
                    "trailing '_' in number literal",
                ));
            }

            let is_float_dot =
                bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit);
            if is_float_dot || matches!(bytes.get(i), Some(b'e' | b'E')) {
                let mut raw = int_digits;
                if is_float_dot {
                    raw.push('.');
                    i += 1;
                    col += 1;
                    let mut saw_frac = false;
                    let mut prev_u = false;
                    while i < bytes.len() {
                        let d = bytes[i];
                        if d.is_ascii_digit() {
                            raw.push(d as char);
                            saw_frac = true;
                            prev_u = false;
                            i += 1;
                            col += 1;
                        } else if d == b'_' {
                            if !saw_frac || prev_u {
                                return Err(CompileError::new(
                                    Span::new(start, i + 1, start_line, start_col),
                                    "invalid '_' in float fractional part",
                                ));
                            }
                            prev_u = true;
                            i += 1;
                            col += 1;
                        } else {
                            break;
                        }
                    }
                    if !saw_frac || prev_u {
                        return Err(CompileError::new(
                            Span::new(start, i, start_line, start_col),
                            "invalid fractional part in float literal",
                        ));
                    }
                }
                if matches!(bytes.get(i), Some(b'e' | b'E')) {
                    raw.push('e');
                    i += 1;
                    col += 1;
                    if matches!(bytes.get(i), Some(b'+' | b'-')) {
                        raw.push(bytes[i] as char);
                        i += 1;
                        col += 1;
                    }
                    let mut saw_exp = false;
                    let mut prev_u = false;
                    while i < bytes.len() {
                        let d = bytes[i];
                        if d.is_ascii_digit() {
                            raw.push(d as char);
                            saw_exp = true;
                            prev_u = false;
                            i += 1;
                            col += 1;
                        } else if d == b'_' {
                            if !saw_exp || prev_u {
                                return Err(CompileError::new(
                                    Span::new(start, i + 1, start_line, start_col),
                                    "invalid '_' in float exponent",
                                ));
                            }
                            prev_u = true;
                            i += 1;
                            col += 1;
                        } else {
                            break;
                        }
                    }
                    if !saw_exp || prev_u {
                        return Err(CompileError::new(
                            Span::new(start, i, start_line, start_col),
                            "invalid exponent in float literal",
                        ));
                    }
                }
                tokens.push(Token {
                    kind: TokenKind::FloatLit(raw),
                    span: Span::new(start, i, start_line, start_col),
                });
            } else {
                tokens.push(Token {
                    kind: TokenKind::IntLit(int_digits),
                    span: Span::new(start, i, start_line, start_col),
                });
            }
            continue;
        }

        // Identifier or keyword [A-Za-z_][A-Za-z0-9_]*
        if b.is_ascii_alphabetic() || b == b'_' {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
                col += 1;
            }
            let ident = src[start..i].to_string();
            let kw_opt = keyword_of(&ident);
            let kind = match kw_opt {
                Some(kw) => TokenKind::Kw(kw),
                None => TokenKind::Ident(ident),
            };
            tokens.push(Token {
                kind,
                span: Span::new(start, i, start_line, start_col),
            });
            if kw_opt == Some(Kw::Asm) {
                let mut look_i = i;
                let mut look_line = line;
                let mut look_col = col;
                while look_i < bytes.len() {
                    let ch = bytes[look_i];
                    if matches!(ch, b' ' | b'\t' | b'\r' | b'\n') {
                        advance_char(&mut look_i, &mut look_line, &mut look_col);
                    } else if ch == b'/' && bytes.get(look_i + 1) == Some(&b'/') {
                        while look_i < bytes.len() && bytes[look_i] != b'\n' {
                            advance_char(&mut look_i, &mut look_line, &mut look_col);
                        }
                    } else if ch == b'/' && bytes.get(look_i + 1) == Some(&b'*') {
                        advance_char(&mut look_i, &mut look_line, &mut look_col);
                        advance_char(&mut look_i, &mut look_line, &mut look_col);
                        while look_i < bytes.len() {
                            if bytes[look_i] == b'*' && bytes.get(look_i + 1) == Some(&b'/') {
                                advance_char(&mut look_i, &mut look_line, &mut look_col);
                                advance_char(&mut look_i, &mut look_line, &mut look_col);
                                break;
                            }
                            advance_char(&mut look_i, &mut look_line, &mut look_col);
                        }
                    } else {
                        break;
                    }
                }
                if bytes.get(look_i) == Some(&b'{') {
                    let body_start = look_i;
                    let body_line = look_line;
                    let body_col = look_col;
                    i = look_i;
                    line = look_line;
                    col = look_col;
                    advance_char(&mut i, &mut line, &mut col); // consume '{'
                    let raw_start = i;
                    let mut raw_end = i;
                    let mut depth = 1usize;
                    let mut closed = false;
                    while i < bytes.len() {
                        let ch = bytes[i];
                        if ch == b'"' {
                            advance_char(&mut i, &mut line, &mut col);
                            while i < bytes.len() {
                                let sc = bytes[i];
                                if sc == b'\\' {
                                    advance_char(&mut i, &mut line, &mut col);
                                    advance_char(&mut i, &mut line, &mut col);
                                } else if sc == b'"' {
                                    advance_char(&mut i, &mut line, &mut col);
                                    break;
                                } else if sc == b'\n' {
                                    break;
                                } else {
                                    advance_char(&mut i, &mut line, &mut col);
                                }
                            }
                        } else if ch == b';' || (ch == b'/' && bytes.get(i + 1) == Some(&b'/')) {
                            while i < bytes.len() && bytes[i] != b'\n' {
                                advance_char(&mut i, &mut line, &mut col);
                            }
                        } else if ch == b'/' && bytes.get(i + 1) == Some(&b'*') {
                            advance_char(&mut i, &mut line, &mut col);
                            advance_char(&mut i, &mut line, &mut col);
                            while i < bytes.len() {
                                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                                    advance_char(&mut i, &mut line, &mut col);
                                    advance_char(&mut i, &mut line, &mut col);
                                    break;
                                }
                                advance_char(&mut i, &mut line, &mut col);
                            }
                        } else if ch == b'{' {
                            depth += 1;
                            advance_char(&mut i, &mut line, &mut col);
                        } else if ch == b'}' {
                            depth -= 1;
                            if depth == 0 {
                                raw_end = i;
                                advance_char(&mut i, &mut line, &mut col);
                                closed = true;
                                break;
                            }
                            advance_char(&mut i, &mut line, &mut col);
                        } else {
                            advance_char(&mut i, &mut line, &mut col);
                        }
                    }
                    if !closed {
                        return Err(CompileError::new(
                            Span::new(body_start, i, body_line, body_col),
                            "unterminated asm block",
                        ));
                    }
                    tokens.push(Token {
                        kind: TokenKind::AsmBody(src[raw_start..raw_end].to_string()),
                        span: Span::new(body_start, i, body_line, body_col),
                    });
                }
            }
            continue;
        }

        // Punctuation and operators
        let next = bytes.get(i + 1).copied();
        let (kind, len) = match (b, next) {
            (b'-', Some(b'>')) => (TokenKind::Arrow, 2),
            (b'-', Some(b'=')) => (TokenKind::MinusEq, 2),
            (b'+', Some(b'=')) => (TokenKind::PlusEq, 2),
            (b'*', Some(b'=')) => (TokenKind::StarEq, 2),
            (b'/', Some(b'=')) => (TokenKind::SlashEq, 2),
            (b'%', Some(b'=')) => (TokenKind::PercentEq, 2),
            (b'=', Some(b'=')) => (TokenKind::EqEq, 2),
            (b'!', Some(b'=')) => (TokenKind::BangEq, 2),
            (b'<', Some(b'=')) => (TokenKind::Le, 2),
            (b'>', Some(b'=')) => (TokenKind::Ge, 2),
            (b'&', Some(b'&')) => (TokenKind::AmpAmp, 2),
            (b'|', Some(b'|')) => (TokenKind::PipePipe, 2),
            (b'(', _) => {
                paren_depth += 1;
                (TokenKind::LParen, 1)
            }
            (b')', _) => {
                paren_depth = paren_depth.saturating_sub(1);
                (TokenKind::RParen, 1)
            }
            (b'[', _) => {
                bracket_depth += 1;
                (TokenKind::LBracket, 1)
            }
            (b']', _) => {
                bracket_depth = bracket_depth.saturating_sub(1);
                (TokenKind::RBracket, 1)
            }
            (b'{', _) => {
                if let Some(top) = interp_stack.last_mut() {
                    top.brace_depth += 1;
                }
                (TokenKind::LBrace, 1)
            }
            (b'}', _) => {
                if let Some(top) = interp_stack.last_mut() {
                    if top.brace_depth == 0 {
                        let frame = interp_stack.pop().unwrap();
                        advance_char(&mut i, &mut line, &mut col);
                        scan_string_segment(
                            src,
                            frame.quote,
                            true,
                            start,
                            start_line,
                            start_col,
                            &mut i,
                            &mut line,
                            &mut col,
                            &mut tokens,
                            &mut interp_stack,
                        )?;
                        continue;
                    }
                    top.brace_depth -= 1;
                }
                (TokenKind::RBrace, 1)
            }
            (b',', _) => (TokenKind::Comma, 1),
            (b':', _) => (TokenKind::Colon, 1),
            (b';', _) => (TokenKind::Semi, 1),
            (b'.', Some(b'.')) if bytes.get(i + 2) == Some(&b'.') => (TokenKind::Ellipsis, 3),
            (b'.', Some(b'.')) => {
                return Err(CompileError::new(
                    Span::new(start, start + 2, start_line, start_col),
                    "expected '...' or a single '.'",
                ))
            }
            (b'.', _) => (TokenKind::Dot, 1),
            (b'?', _) => (TokenKind::Question, 1),
            (b'+', _) => (TokenKind::Plus, 1),
            (b'-', _) => (TokenKind::Minus, 1),
            (b'*', _) => (TokenKind::Star, 1),
            (b'/', _) => (TokenKind::Slash, 1),
            (b'%', _) => (TokenKind::Percent, 1),
            (b'=', _) => (TokenKind::Eq, 1),
            (b'<', _) => (TokenKind::Lt, 1),
            (b'>', _) => (TokenKind::Gt, 1),
            (b'!', _) => (TokenKind::Bang, 1),
            (b'~', _) => (TokenKind::Tilde, 1),
            (b'&', _) => (TokenKind::Amp, 1),
            (b'|', _) => (TokenKind::Pipe, 1),
            (b'^', _) => (TokenKind::Caret, 1),
            _ => {
                let ch = src[start..].chars().next().unwrap_or('?');
                return Err(CompileError::new(
                    Span::new(start, start + ch.len_utf8(), start_line, start_col),
                    format!("unexpected character '{ch}'"),
                ));
            }
        };
        i += len;
        col += len;
        tokens.push(Token {
            kind,
            span: Span::new(start, i, start_line, start_col),
        });
    }

    if let Some(frame) = interp_stack.last() {
        return Err(CompileError::new(
            Span::new(frame.start, i, frame.start_line, frame.start_col),
            "unterminated string interpolation",
        ));
    }

    tokens.push(Token {
        kind: TokenKind::Eof,
        span: Span::new(i, i, line, col),
    });
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ellipsis_and_member_dot() {
        let tokens = tokenize("...x.y").unwrap();
        assert_eq!(tokens[0].kind, TokenKind::Ellipsis);
        assert_eq!(tokens[2].kind, TokenKind::Dot);
        assert!(tokenize("..").is_err());
    }

    #[test]
    fn greedy_0t_and_context_newlines() {
        // `0t++` is a single greedy 2-trit literal; `0t+ + 1` splits into 1-trit literal `+` 1.
        let t1 = tokenize("val x = 0t++\nval y = (0t+\n+ 1)").unwrap();
        assert!(t1.iter().any(|t| matches!(
            &t.kind,
            TokenKind::TritLit {
                raw,
                single_trit: false
            } if raw == "++"
        )));
        // Inside parens, newlines are suppressed!
        let paren_idx = t1.iter().position(|t| t.kind == TokenKind::LParen).unwrap();
        let rparen_idx = t1.iter().position(|t| t.kind == TokenKind::RParen).unwrap();
        assert!(t1[paren_idx..=rparen_idx]
            .iter()
            .all(|t| t.kind != TokenKind::Newline));
        assert!(matches!(
            &t1[paren_idx + 1].kind,
            TokenKind::TritLit {
                raw,
                single_trit: true
            } if raw == "+"
        ));
        assert_eq!(t1[paren_idx + 2].kind, TokenKind::Plus);
    }

    #[test]
    fn rejects_invalid_escapes_and_underscores() {
        assert!(tokenize("100__0").is_err());
        assert!(tokenize("0t+_").is_err());
        assert!(tokenize("0t+__0").is_err());
        assert!(tokenize("'bad\\q'").is_err());
        assert!(tokenize("'line\nbreak'").is_err());
    }

    #[test]
    fn lexes_pub_keyword_and_raw_asm_block() {
        let toks = tokenize(
            "pub func f() -> unit { unsafe { asm { ADD.27 [x], [a], [b], 1 ; } comment\n SYSCALL [resp], [req] } }",
        )
        .unwrap();
        assert!(matches!(toks[0].kind, TokenKind::Kw(Kw::Pub)));
        assert!(toks.iter().any(|t| matches!(
            &t.kind,
            TokenKind::AsmBody(raw) if raw.contains("ADD.27 [x]") && raw.contains("SYSCALL [resp]")
        )));
        assert!(tokenize("asm { ADD.27 [x], [a], [b], 1").is_err());
    }
}
