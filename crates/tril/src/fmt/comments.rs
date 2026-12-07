//! Comment & blank-line scanner and cursor for lossless Tril source formatting.

use std::collections::HashSet;

use crate::lexer::{Token, TokenKind};
use crate::span::Span;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CommentKind {
    Line,
    Block,
}

#[derive(Clone, Debug)]
pub(crate) struct Comment {
    pub span: Span,
    pub line: usize,
    pub end_line: usize,
    pub is_trailing: bool,
    pub text: String,
    pub kind: CommentKind,
}

pub(crate) fn scan_comments_and_blanks(
    src: &str,
    tokens: &[Token],
) -> (Vec<Comment>, HashSet<usize>) {
    let skip_spans: Vec<(usize, usize)> = tokens
        .iter()
        .filter(|t| {
            matches!(
                t.kind,
                TokenKind::StringLit(_)
                    | TokenKind::StringInterpStart(_)
                    | TokenKind::StringInterpMid(_)
                    | TokenKind::StringInterpEnd(_)
                    | TokenKind::AsmBody(_)
            )
        })
        .map(|t| (t.span.start, t.span.end))
        .collect();

    let mut blank_lines = HashSet::new();
    let mut line_no = 1usize;
    let mut line_start = 0usize;
    for (idx, b) in src.bytes().enumerate() {
        if b == b'\n' {
            if src[line_start..idx].trim().is_empty() {
                blank_lines.insert(line_no);
            }
            line_no += 1;
            line_start = idx + 1;
        }
    }
    if line_start < src.len() && src[line_start..].trim().is_empty() {
        blank_lines.insert(line_no);
    }

    let bytes = src.as_bytes();
    let mut comments = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut col = 1usize;
    let mut line_has_code = false;
    let mut skip_idx = 0usize;

    let advance_to =
        |target: usize, idx: &mut usize, l: &mut usize, c: &mut usize, hc: &mut bool| {
            while *idx < target && *idx < bytes.len() {
                let ch = src[*idx..].chars().next().unwrap();
                *idx += ch.len_utf8();
                if ch == '\n' {
                    *l += 1;
                    *c = 1;
                    *hc = false;
                } else {
                    *c += 1;
                }
            }
        };

    while i < bytes.len() {
        while skip_idx < skip_spans.len() && skip_spans[skip_idx].1 <= i {
            skip_idx += 1;
        }
        if let Some(&(s, e)) = skip_spans.get(skip_idx)
            && i >= s
            && i < e
        {
            line_has_code = true;
            advance_to(e, &mut i, &mut line, &mut col, &mut line_has_code);
            continue;
        }

        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            let start = i;
            let sline = line;
            let scol = col;
            let trailing = line_has_code;
            while i < bytes.len() && bytes[i] != b'\n' {
                let ch = src[i..].chars().next().unwrap();
                i += ch.len_utf8();
                col += 1;
            }
            let text = src[start..i].trim_end_matches('\r').to_string();
            comments.push(Comment {
                span: Span::new(start, i, sline, scol),
                line: sline,
                end_line: sline,
                is_trailing: trailing,
                text,
                kind: CommentKind::Line,
            });
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            let sline = line;
            let scol = col;
            let trailing = line_has_code;
            i += 2;
            col += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    col += 2;
                    break;
                }
                let ch = src[i..].chars().next().unwrap();
                i += ch.len_utf8();
                if ch == '\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
            }
            let end_line = line;
            let text = src[start..i].to_string();
            comments.push(Comment {
                span: Span::new(start, i, sline, scol),
                line: sline,
                end_line,
                is_trailing: trailing,
                text,
                kind: CommentKind::Block,
            });
            line_has_code = true;
            continue;
        }

        let ch = src[i..].chars().next().unwrap();
        i += ch.len_utf8();
        if ch == '\n' {
            line += 1;
            col = 1;
            line_has_code = false;
        } else {
            col += 1;
            if !ch.is_whitespace() {
                line_has_code = true;
            }
        }
    }

    (comments, blank_lines)
}

pub(crate) struct CommentCursor {
    pub comments: Vec<Comment>,
    pub next: usize,
    pub blank_lines: HashSet<usize>,
    pub last_line: usize,
}

impl CommentCursor {
    pub fn new(comments: Vec<Comment>, blank_lines: HashSet<usize>) -> Self {
        Self {
            comments,
            next: 0,
            blank_lines,
            last_line: 0,
        }
    }

    pub fn has_blank_between(&self, from_line: usize, to_line: usize) -> bool {
        if from_line == 0 || to_line <= from_line + 1 {
            return false;
        }
        ((from_line + 1)..to_line).any(|l| self.blank_lines.contains(&l))
    }

    pub fn has_comment_in_span(&self, span: Span) -> bool {
        self.comments[self.next..]
            .iter()
            .any(|c| c.span.start >= span.start && c.span.end <= span.end)
    }

    pub fn emit_leading(
        &mut self,
        before_pos: usize,
        allow_leading_blank: bool,
        indent: usize,
        out: &mut String,
    ) {
        let mut first = true;
        while self.next < self.comments.len() && self.comments[self.next].span.start < before_pos {
            let c = self.comments[self.next].clone();
            self.next += 1;
            if (!first || allow_leading_blank)
                && self.has_blank_between(self.last_line, c.line)
                && !out.ends_with("\n\n")
            {
                out.push('\n');
            }
            first = false;
            Self::write_comment(out, indent, &c);
            out.push('\n');
            self.last_line = c.end_line;
        }
    }

    pub fn emit_trailing_on_line(&mut self, line: usize, out: &mut String) {
        while self.next < self.comments.len() {
            let c = &self.comments[self.next];
            if c.line == line && c.is_trailing {
                let c = c.clone();
                self.next += 1;
                out.push_str("  ");
                out.push_str(c.text.trim_end());
                self.last_line = c.end_line;
                if c.kind == CommentKind::Line {
                    break;
                }
            } else {
                break;
            }
        }
    }

    pub fn emit_all_remaining(
        &mut self,
        indent: usize,
        allow_leading_blank: bool,
        out: &mut String,
    ) {
        self.emit_leading(usize::MAX, allow_leading_blank, indent, out);
    }

    fn write_comment(out: &mut String, indent: usize, c: &Comment) {
        let pad = "    ".repeat(indent);
        match c.kind {
            CommentKind::Line => {
                out.push_str(&pad);
                out.push_str(c.text.trim_end());
            }
            CommentKind::Block => {
                let mut lines = c.text.lines();
                if let Some(first) = lines.next() {
                    out.push_str(&pad);
                    out.push_str(first.trim_end());
                }
                for rest in lines {
                    out.push('\n');
                    let trimmed = rest.trim_end();
                    if trimmed.is_empty() {
                        continue;
                    }
                    out.push_str(&pad);
                    out.push_str(trimmed.trim_start());
                }
            }
        }
    }
}
