//! Shared parsing and formatting helpers for `.meta`, `.dyna_need`, and `.dyna_import` directives.

use std::fmt::Write;

use btvm::perm::PermissionManifest;
use btvm::pkg_meta::{ContentHash, DynaImport, DynaNeed, PackageMeta, SemVer, VersionReq};

use crate::assembler::expr::{Checked, Expr, Symbols};
use crate::assembler::operand::utf8_literal;

/// Quote-aware comma splitter so strings like `">=1.0.0, <2.0.0"` remain intact.
pub(crate) fn split_directive_args(input: &str) -> Checked<Vec<&str>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in trimmed.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                let part = trimmed[start..idx].trim();
                if part.is_empty() {
                    return Err("empty directive operand".into());
                }
                parts.push(part);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if in_quotes {
        return Err("unterminated quoted string in directive".into());
    }
    let tail = trimmed[start..].trim();
    if tail.is_empty() {
        return Err("trailing comma in directive".into());
    }
    parts.push(tail);
    Ok(parts)
}

pub(crate) fn parse_string_lit(input: &str) -> Checked<String> {
    utf8_literal(input.trim())
}

pub(crate) fn parse_i64_lit(input: &str) -> Checked<i64> {
    let syms = Symbols::default();
    let expr = Expr::parse(input.trim(), &syms)?;
    let val = expr.value(&syms, &[])?;
    i64::try_from(val).map_err(|_| format!("integer literal {val} exceeds i64 range"))
}

pub(crate) fn parse_meta_directive(args: &str) -> Checked<PackageMeta> {
    let parts = split_directive_args(args)?;
    if parts.len() != 2 && parts.len() != 3 {
        return Err(
            ".meta expects 2 or 3 arguments: \"<name>\", \"<semver>\"[, \"<sha256>\"]".into(),
        );
    }
    let name = parse_string_lit(parts[0])?;
    let ver_str = parse_string_lit(parts[1])?;
    let version = SemVer::parse(&ver_str)?;
    let hash = if parts.len() == 3 {
        let hex = parse_string_lit(parts[2])?;
        ContentHash::from_hex(&hex)?
    } else {
        ContentHash::ZERO
    };
    let meta = PackageMeta::new(name, version, hash);
    meta.validate()?;
    Ok(meta)
}

pub(crate) fn parse_perm_directive(args: &str) -> Checked<String> {
    let parts = split_directive_args(args)?;
    if parts.len() != 1 {
        return Err(".perm expects 1 argument: \"<rule>\"".into());
    }
    let rule = parse_string_lit(parts[0])?;
    let manifest = PermissionManifest::new(vec![rule])?;
    Ok(manifest.rules().first().cloned().unwrap_or_default())
}

pub(crate) fn parse_dyna_need_directive(args: &str) -> Checked<DynaNeed> {
    let parts = split_directive_args(args)?;
    if parts.len() != 2 && parts.len() != 3 {
        return Err(
            ".dyna_need expects 2 or 3 arguments: \"<name>\", \"<ver_req>\"[, \"<sha256>\"]".into(),
        );
    }
    let name = parse_string_lit(parts[0])?;
    if name.is_empty() {
        return Err(".dyna_need library name cannot be empty".into());
    }
    let req_str = parse_string_lit(parts[1])?;
    VersionReq::parse(&req_str)?;
    let preferred_hash = if parts.len() == 3 {
        let hex = parse_string_lit(parts[2])?;
        ContentHash::from_hex(&hex)?
    } else {
        ContentHash::ZERO
    };
    Ok(DynaNeed {
        name,
        version_req: req_str,
        preferred_hash,
    })
}

pub(crate) fn parse_dyna_import_directive(args: &str) -> Checked<(u32, String, i64, &str)> {
    let parts = split_directive_args(args)?;
    if parts.len() != 4 {
        return Err(
            ".dyna_import expects 4 arguments: <need_idx>, \"<symbol>\", <abi_fp>, <slot_expr>"
                .into(),
        );
    }
    let need_raw = parse_i64_lit(parts[0])?;
    let need_idx = u32::try_from(need_raw)
        .map_err(|_| format!(".dyna_import need_idx {need_raw} is out of u32 range"))?;
    let symbol = parse_string_lit(parts[1])?;
    if symbol.is_empty() {
        return Err(".dyna_import symbol name cannot be empty".into());
    }
    let abi_fingerprint = parse_i64_lit(parts[2])?;
    Ok((need_idx, symbol, abi_fingerprint, parts[3]))
}

fn write_escaped(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            _ => out.push(ch),
        }
    }
    out.push('"');
}

pub(crate) fn format_meta_directive(out: &mut String, meta: &PackageMeta) {
    out.push_str(".meta ");
    write_escaped(out, &meta.name);
    out.push_str(", ");
    write_escaped(out, &meta.version.to_string());
    out.push_str(", ");
    write_escaped(out, &meta.content_hash.to_hex());
    out.push('\n');
}

pub(crate) fn format_perm_directive(out: &mut String, rule: &str) {
    out.push_str(".perm ");
    write_escaped(out, rule);
    out.push('\n');
}

pub(crate) fn format_dyna_need_directive(out: &mut String, need: &DynaNeed) {
    out.push_str(".dyna_need ");
    write_escaped(out, &need.name);
    out.push_str(", ");
    write_escaped(out, &need.version_req);
    out.push_str(", ");
    write_escaped(out, &need.preferred_hash.to_hex());
    out.push('\n');
}

pub(crate) fn format_dyna_import_directive(out: &mut String, imp: &DynaImport, slot_addr: i64) {
    let _ = write!(out, ".dyna_import {}, ", imp.need_idx);
    write_escaped(out, &imp.symbol);
    let _ = writeln!(out, ", {}, {slot_addr}", imp.abi_fingerprint);
}
