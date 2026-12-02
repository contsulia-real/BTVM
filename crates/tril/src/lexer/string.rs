use crate::diag::CompileError;
use crate::span::Span;

use super::{Token, TokenKind};

pub(super) struct InterpFrame {
    pub(super) quote: u8,
    pub(super) brace_depth: usize,
    pub(super) start: usize,
    pub(super) start_line: usize,
    pub(super) start_col: usize,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_string_segment(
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
