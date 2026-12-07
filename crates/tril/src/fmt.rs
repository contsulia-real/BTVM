//! Canonical, comment-preserving source code formatter for Tril.

use crate::diag::CompileError;
use crate::lexer;
use crate::parser;

mod comments;
mod decl;
mod expr;
mod stmt;
#[cfg(test)]
mod tests;

use comments::{CommentCursor, scan_comments_and_blanks};

pub(crate) struct Fmt<'a> {
    pub(crate) src: &'a str,
    pub(crate) line_starts: Vec<usize>,
    pub(crate) out: String,
    pub(crate) indent: usize,
    pub(crate) comments: CommentCursor,
}

impl<'a> Fmt<'a> {
    fn new(src: &'a str, comments: CommentCursor) -> Self {
        let mut line_starts = vec![0];
        for (idx, b) in src.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            src,
            line_starts,
            out: String::with_capacity(src.len()),
            indent: 0,
            comments,
        }
    }

    pub(crate) fn sub(
        src: &'a str,
        indent: usize,
        comment_next: usize,
        last_line: usize,
        parent: &CommentCursor,
    ) -> Self {
        Self {
            src,
            line_starts: Vec::new(),
            out: String::new(),
            indent,
            comments: CommentCursor {
                comments: parent.comments.clone(),
                next: comment_next,
                blank_lines: parent.blank_lines.clone(),
                last_line,
            },
        }
    }

    pub(crate) fn write_indent(&mut self) {
        for _ in 0..self.indent {
            self.out.push_str("    ");
        }
    }

    pub(crate) fn cur_col(&self) -> usize {
        self.out
            .rsplit('\n')
            .next()
            .map_or(0, |line| line.chars().count())
    }

    pub(crate) fn line_of_offset(&self, offset: usize) -> usize {
        if self.line_starts.is_empty() {
            let mut line = 1usize;
            for b in self.src.as_bytes().iter().take(offset) {
                if *b == b'\n' {
                    line += 1;
                }
            }
            return line;
        }
        let idx = self.line_starts.partition_point(|&start| start <= offset);
        idx.max(1)
    }
}

/// Formats a Tril source file using canonical 4-space indentation, LF line endings, and comment preservation.
pub fn format_source(src: &str) -> Result<String, CompileError> {
    let tokens = lexer::tokenize(src)?;
    let (comments, blank_lines) = scan_comments_and_blanks(src, &tokens);
    let prog = parser::parse(tokens)?;

    let mut fmt = Fmt::new(src, CommentCursor::new(comments, blank_lines));
    fmt.format_program(&prog);

    let trimmed = fmt.out.trim_end_matches(['\n', '\r']);
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let mut result = String::with_capacity(trimmed.len() + 1);
    for line in trimmed.lines() {
        result.push_str(line.trim_end());
        result.push('\n');
    }
    Ok(result)
}
