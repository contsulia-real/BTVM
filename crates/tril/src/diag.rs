//! Diagnostics for the Tril compiler.

use std::fmt;

use crate::span::Span;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompileError {
    pub span: Span,
    pub message: String,
}

impl CompileError {
    pub fn new(span: Span, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
        }
    }

    /// Formats this diagnostic with the offending source line and caret highlight when
    /// `span.line` maps to a valid 1-based line in `source`.
    pub fn render_with_source(&self, path: &str, source: &str) -> String {
        if self.span.line == 0 {
            return format!("error: {}", self.message);
        }
        let Some(src_line) = source.lines().nth(self.span.line - 1) else {
            return format!("error: {self}");
        };
        let line_no = self.span.line;
        let gutter_width = line_no.to_string().len();
        let col_1 = self.span.col.max(1);

        let mut expanded_line = String::with_capacity(src_line.len());
        let mut padding = String::new();
        let mut char_pos = 1usize;
        for ch in src_line.chars() {
            if ch == '\t' {
                expanded_line.push_str("    ");
                if char_pos < col_1 {
                    padding.push_str("    ");
                }
            } else {
                expanded_line.push(ch);
                if char_pos < col_1 {
                    padding.push(' ');
                }
            }
            char_pos += 1;
        }
        if char_pos <= col_1 {
            padding.extend(std::iter::repeat_n(' ', col_1 - char_pos));
        }

        let span_chars = if self.span.end > self.span.start {
            let bytes = source.as_bytes();
            let start = self.span.start.min(bytes.len());
            let end = self.span.end.min(bytes.len());
            let slice = &source[start..end];
            let first_line = slice.lines().next().unwrap_or("");
            let max_rem = src_line.chars().count().saturating_sub(col_1 - 1).max(1);
            first_line.chars().count().clamp(1, max_rem)
        } else {
            1
        };
        let mut carets = String::with_capacity(span_chars);
        carets.push('^');
        for _ in 1..span_chars {
            carets.push('~');
        }

        format!(
            "error: {msg}\n{pad:>gutter_width$}--> {path}:{line}:{col}\n{pad:>gutter_width$} |\n{line_no:>gutter_width$} | {expanded_line}\n{pad:>gutter_width$} | {padding}{carets}",
            msg = self.message,
            pad = "",
            line = self.span.line,
            col = col_1,
        )
    }
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.span.line > 0 {
            write!(
                f,
                "line {}:{}: {}",
                self.span.line, self.span.col, self.message
            )
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for CompileError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_single_and_multi_char_spans_with_tabs_and_fallbacks() {
        let src = "func main() -> i27 {\n\tval x: i27 = \"bad\"\n}\n";
        let line2_start = src.find('\t').unwrap();
        let lit_start = src.find("\"bad\"").unwrap();
        let err = CompileError::new(Span::new(lit_start, lit_start + 5, 2, 15), "type mismatch");
        let rendered = err.render_with_source("demo.tril", src);
        assert!(rendered.contains("error: type mismatch\n"), "{rendered}");
        assert!(rendered.contains(" --> demo.tril:2:15\n"), "{rendered}");
        assert!(
            rendered.contains("2 |     val x: i27 = \"bad\"\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  |                  ^~~~~"),
            "{rendered}"
        );

        let tab_err = CompileError::new(Span::new(line2_start, line2_start, 2, 1), "tab start");
        let r2 = tab_err.render_with_source("demo.tril", src);
        assert!(r2.contains("2 |     val x: i27 = \"bad\"\n  | ^"), "{r2}");

        let no_span = CompileError::new(Span::default(), "missing main");
        assert_eq!(
            no_span.render_with_source("demo.tril", src),
            "error: missing main"
        );

        let oob_span = CompileError::new(Span::new(0, 0, 99, 3), "oob");
        assert_eq!(
            oob_span.render_with_source("demo.tril", src),
            "error: line 99:3: oob"
        );
    }
}
