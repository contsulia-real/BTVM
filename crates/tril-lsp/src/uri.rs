//! `file://` URI conversions, normalized disk path keys, and UTF-16 LSP line/column indexing.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use tril::span::Span;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

/// Strips Windows `\\?\` verbatim prefixes produced by `fs::canonicalize`.
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// Normalizes a filesystem path into a canonical comparison key across editor URIs and disk reads.
pub fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return normalize_lexical(&strip_verbatim_prefix(&canon));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(canon_parent) = fs::canonicalize(parent)
        && let Some(name) = path.file_name()
    {
        return normalize_lexical(&strip_verbatim_prefix(&canon_parent).join(name));
    }
    normalize_lexical(&strip_verbatim_prefix(path))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Prefix(prefix) => {
                let raw = prefix.as_os_str().to_string_lossy();
                if raw.len() == 2 && raw.as_bytes()[1] == b':' {
                    let upper = raw.to_ascii_uppercase();
                    out.push(upper);
                } else {
                    out.push(prefix.as_os_str());
                }
            }
            Component::RootDir | Component::Normal(_) => out.push(comp.as_os_str()),
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn push_percent_encoded_path(out: &mut String, segment: &str) {
    for &b in segment.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/');
        if safe {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
}

/// Converts a `file://` URI into a normalized `PathBuf`.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let (authority, path_part) = if let Some(after_slash) = rest.strip_prefix('/') {
        ("", after_slash)
    } else {
        let slash = rest.find('/')?;
        (&rest[..slash], &rest[slash + 1..])
    };

    let decoded = percent_decode(path_part);
    let bytes = decoded.as_bytes();
    if cfg!(windows) {
        if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
            let unc = format!(r"\\{authority}\{}", decoded.replace('/', r"\"));
            return Some(normalize_path(Path::new(&unc)));
        }
        // Windows URI form `/c:/Users/...`
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let win = decoded.replace('/', r"\");
            return Some(normalize_path(Path::new(&win)));
        }
        let win = format!("/{}", decoded).replace('/', r"\");
        Some(normalize_path(Path::new(&win)))
    } else {
        let unix = format!("/{decoded}");
        Some(normalize_path(Path::new(&unix)))
    }
}

/// Converts a filesystem path into a canonical `file://` URI.
pub fn path_to_uri(path: &Path) -> String {
    let clean = strip_verbatim_prefix(path);
    let mut raw = clean.to_string_lossy().replace('\\', "/");
    if raw.len() >= 2 && raw.as_bytes()[1] == b':' {
        let drive = (raw.as_bytes()[0] as char).to_ascii_lowercase();
        let rest = &raw[2..];
        let mut out = format!("file:///{drive}%3A");
        push_percent_encoded_path(&mut out, rest);
        return out;
    }
    if let Some(unc) = raw.strip_prefix("//") {
        let mut out = String::from("file://");
        push_percent_encoded_path(&mut out, unc);
        return out;
    }
    if !raw.starts_with('/') {
        raw.insert(0, '/');
    }
    let mut out = String::from("file://");
    push_percent_encoded_path(&mut out, &raw);
    out
}

/// Precomputed byte-offset <-> UTF-16 LSP position index for a single source buffer.
#[derive(Clone, Debug)]
pub struct LineIndex {
    len: usize,
    line_starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(source: &str) -> Self {
        let mut line_starts = vec![0usize];
        for (idx, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            len: source.len(),
            line_starts,
        }
    }

    pub fn offset_to_position(&self, source: &str, offset: usize) -> LspPosition {
        let clamped = offset.min(self.len);
        let line = match self.line_starts.binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line];
        let slice = source
            .get(line_start..clamped)
            .unwrap_or_else(|| &source[line_start..]);
        let utf16_col: usize = slice.chars().map(char::len_utf16).sum();
        LspPosition {
            line: line as u32,
            character: utf16_col as u32,
        }
    }

    pub fn position_to_offset(&self, source: &str, pos: LspPosition) -> usize {
        let line_idx = (pos.line as usize).min(self.line_starts.len().saturating_sub(1));
        let start = self.line_starts[line_idx];
        let next_start = self
            .line_starts
            .get(line_idx + 1)
            .copied()
            .unwrap_or(self.len);
        let raw_line = &source[start..next_start];
        let line_text = raw_line.trim_end_matches(['\r', '\n']);

        let mut utf16 = 0u32;
        for (byte_idx, ch) in line_text.char_indices() {
            if utf16 >= pos.character {
                return start + byte_idx;
            }
            utf16 += ch.len_utf16() as u32;
        }
        start + line_text.len()
    }

    pub fn span_to_range(&self, source: &str, span: Span) -> LspRange {
        if span.end >= span.start && span.end <= self.len && (span.start > 0 || span.end > 0) {
            return LspRange {
                start: self.offset_to_position(source, span.start),
                end: self.offset_to_position(source, span.end),
            };
        }
        if span.line > 0 {
            let line = (span.line - 1).min(self.line_starts.len().saturating_sub(1)) as u32;
            let character = span.col.saturating_sub(1) as u32;
            let pos = LspPosition { line, character };
            return LspRange {
                start: pos,
                end: LspPosition {
                    line,
                    character: character + 1,
                },
            };
        }
        LspRange::default()
    }
}
