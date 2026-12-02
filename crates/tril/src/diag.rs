//! Diagnostics for the Tril compiler.

use std::fmt;

use crate::span::Span;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiagNote {
    pub span: Option<Span>,
    pub file: Option<String>,
    pub source: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct DiagDetail {
    file: Option<String>,
    source: Option<String>,
    notes: Vec<DiagNote>,
    related: Vec<CompileError>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompileError {
    pub span: Span,
    pub message: String,
    detail: Option<Box<DiagDetail>>,
}

impl CompileError {
    pub fn new(span: Span, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
            detail: None,
        }
    }

    fn detail_mut(&mut self) -> &mut DiagDetail {
        self.detail.get_or_insert_with(Box::default)
    }

    pub fn file(&self) -> Option<&str> {
        self.detail.as_deref().and_then(|d| d.file.as_deref())
    }

    pub fn source(&self) -> Option<&str> {
        self.detail.as_deref().and_then(|d| d.source.as_deref())
    }

    pub fn notes(&self) -> &[DiagNote] {
        self.detail
            .as_deref()
            .map(|d| d.notes.as_slice())
            .unwrap_or(&[])
    }

    pub fn related_errors(&self) -> &[CompileError] {
        self.detail
            .as_deref()
            .map(|d| d.related.as_slice())
            .unwrap_or(&[])
    }

    pub fn error_count(&self) -> usize {
        1 + self.related_errors().len()
    }

    /// Attaches the offending file path and source text once (keeping the innermost module).
    pub fn with_source(mut self, file: impl Into<String>, source: impl Into<String>) -> Self {
        let detail = self.detail_mut();
        if detail.file.is_none() {
            detail.file = Some(file.into());
            detail.source = Some(source.into());
        }
        self
    }

    /// Adds a secondary span-annotated note using the primary error's source context.
    pub fn with_note(mut self, span: Span, message: impl Into<String>) -> Self {
        self.detail_mut().notes.push(DiagNote {
            span: (span.line > 0).then_some(span),
            file: None,
            source: None,
            message: message.into(),
        });
        self
    }

    /// Adds a secondary note pinned to a specific file/source context.
    pub fn with_file_note(
        mut self,
        file: impl Into<String>,
        source: impl Into<String>,
        span: Span,
        message: impl Into<String>,
    ) -> Self {
        self.detail_mut().notes.push(DiagNote {
            span: (span.line > 0).then_some(span),
            file: Some(file.into()),
            source: Some(source.into()),
            message: message.into(),
        });
        self
    }

    /// Adds a spanless help/note line to this diagnostic.
    pub fn with_help(mut self, message: impl Into<String>) -> Self {
        self.detail_mut().notes.push(DiagNote {
            span: None,
            file: None,
            source: None,
            message: message.into(),
        });
        self
    }

    /// Attaches additional independent errors so all diagnostics render together.
    pub fn with_related(mut self, extras: Vec<CompileError>) -> Self {
        if !extras.is_empty() {
            let detail = self.detail_mut();
            for mut extra in extras {
                let nested = extra
                    .detail
                    .as_mut()
                    .map(|d| std::mem::take(&mut d.related))
                    .unwrap_or_default();
                detail.related.push(extra);
                detail.related.extend(nested);
            }
        }
        self
    }

    /// Formats this diagnostic (and any related errors) using attached file/source when present.
    pub fn render(&self) -> String {
        self.render_internal(None, None)
    }

    /// Formats this diagnostic using its attached file/source, falling back to `fallback_path` /
    /// `fallback_source` when no inner module source was attached.
    pub fn render_with_fallback(
        &self,
        fallback_path: &str,
        fallback_source: Option<&str>,
    ) -> String {
        self.render_internal(Some(fallback_path), fallback_source)
    }

    /// Formats this diagnostic with the offending source line and caret highlight when
    /// `span.line` maps to a valid 1-based line in `source`.
    pub fn render_with_source(&self, path: &str, source: &str) -> String {
        self.render_internal(Some(path), Some(source))
    }

    fn render_internal(
        &self,
        fallback_path: Option<&str>,
        fallback_source: Option<&str>,
    ) -> String {
        let mut out = self.render_single(fallback_path, fallback_source);
        let related = self.related_errors();
        if !related.is_empty() {
            for extra in related {
                out.push_str("\n\n");
                out.push_str(&extra.render_single(fallback_path, fallback_source));
            }
            out.push_str(&format!(
                "\n\nerror: aborting due to {} previous errors",
                self.error_count()
            ));
        }
        out
    }

    fn render_single(&self, fallback_path: Option<&str>, fallback_source: Option<&str>) -> String {
        let active_path = self.file().or(fallback_path);
        let active_source = self
            .source()
            .filter(|s| !s.is_empty())
            .or_else(|| fallback_source.filter(|s| !s.is_empty()));

        let mut out = match (active_path, active_source) {
            (Some(path), Some(source)) => {
                render_labeled_snippet("error", &self.message, path, source, self.span, '^', '~')
                    .unwrap_or_else(|| format!("error: {self}"))
            }
            _ => format!("error: {self}"),
        };

        for note in self.notes() {
            out.push('\n');
            let note_path = note.file.as_deref().or(active_path);
            let note_source = note
                .source
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(active_source);
            let rendered_note = match (note.span, note_path, note_source) {
                (Some(span), Some(path), Some(source)) => {
                    render_labeled_snippet("note", &note.message, path, source, span, '-', '-')
                        .unwrap_or_else(|| {
                            format!("note: {path}:{}:{}: {}", span.line, span.col, note.message)
                        })
                }
                (Some(span), Some(path), None) => {
                    format!("note: {path}:{}:{}: {}", span.line, span.col, note.message)
                }
                (Some(span), None, _) => {
                    format!("note: line {}:{}: {}", span.line, span.col, note.message)
                }
                (None, _, _) => format!("note: {}", note.message),
            };
            out.push_str(&rendered_note);
        }

        out
    }
}

fn render_labeled_snippet(
    kind: &str,
    message: &str,
    path: &str,
    source: &str,
    span: Span,
    primary_char: char,
    tail_char: char,
) -> Option<String> {
    if span.line == 0 {
        return None;
    }
    let src_line = source.lines().nth(span.line - 1)?;
    let line_no = span.line;
    let gutter_width = line_no.to_string().len();
    let col_1 = span.col.max(1);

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

    let span_chars = if span.end > span.start {
        let bytes = source.as_bytes();
        let start = span.start.min(bytes.len());
        let end = span.end.min(bytes.len());
        let slice = &source[start..end];
        let first_line = slice.lines().next().unwrap_or("");
        let max_rem = src_line.chars().count().saturating_sub(col_1 - 1).max(1);
        first_line.chars().count().clamp(1, max_rem)
    } else {
        1
    };
    let mut carets = String::with_capacity(span_chars);
    carets.push(primary_char);
    for _ in 1..span_chars {
        carets.push(tail_char);
    }

    Some(format!(
        "{kind}: {message}\n{pad:>gutter_width$}--> {path}:{line_no}:{col_1}\n{pad:>gutter_width$} |\n{line_no:>gutter_width$} | {expanded_line}\n{pad:>gutter_width$} | {padding}{carets}",
        pad = "",
    ))
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.file(), self.span.line > 0) {
            (Some(file), true) => {
                write!(
                    f,
                    "{}:{}:{}: {}",
                    file, self.span.line, self.span.col, self.message
                )
            }
            (Some(file), false) => write!(f, "{}: {}", file, self.message),
            (None, true) => write!(
                f,
                "line {}:{}: {}",
                self.span.line, self.span.col, self.message
            ),
            (None, false) => write!(f, "{}", self.message),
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

    #[test]
    fn renders_secondary_notes_and_related_errors() {
        let src = "func main() -> i27 {\n    val x = \"ok\"\n    val y = x\n    x\n}\n";
        let move_pos = src.find("val y = x").unwrap() + 8;
        let use_pos = src.rfind('x').unwrap();
        let err = CompileError::new(
            Span::new(use_pos, use_pos + 1, 4, 5),
            "use of moved variable 'x'",
        )
        .with_source("main.tril", src)
        .with_note(
            Span::new(move_pos, move_pos + 1, 3, 13),
            "value 'x' was moved here",
        )
        .with_help("consider cloning before moving");
        let extra = CompileError::new(Span::new(0, 4, 1, 1), "second error")
            .with_file_note(
                "other.tril",
                "line one\n",
                Span::new(0, 4, 1, 1),
                "from other file",
            )
            .with_source("main.tril", src);
        let combined = err.with_related(vec![extra]);
        assert_eq!(combined.error_count(), 2);
        let rendered = combined.render();
        assert!(
            rendered.contains("note: value 'x' was moved here\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("3 |     val y = x\n  |             -"),
            "{rendered}"
        );
        assert!(
            rendered.contains("note: consider cloning before moving"),
            "{rendered}"
        );
        assert!(rendered.contains("error: second error"), "{rendered}");
        assert!(rendered.contains(" --> other.tril:1:1"), "{rendered}");
        assert!(
            rendered.contains("error: aborting due to 2 previous errors"),
            "{rendered}"
        );
    }
}
