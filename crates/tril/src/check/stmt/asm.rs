use super::super::*;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    pub(in crate::check) fn check_asm_block(
        &mut self,
        asm_block: &AsmBlock,
    ) -> Result<Vec<TypedAsmPart>, CompileError> {
        let raw = &asm_block.raw;
        let bytes = raw.as_bytes();
        let mut parts = Vec::new();
        let mut raw_start = 0usize;
        let mut i = 0usize;

        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else if bytes[i] == b'\n' {
                        break;
                    } else {
                        i += 1;
                    }
                }
            } else if b == b';' || (b == b'/' && bytes.get(i + 1) == Some(&b'/')) {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else if b == b'[' {
                let bracket_start = i;
                let double_deref = bytes.get(i + 1) == Some(&b'[');
                let inner_start = i + if double_deref { 2 } else { 1 };
                let mut scan = inner_start;
                let mut found_end = None;
                while scan < bytes.len() {
                    if bytes[scan] == b']' {
                        if double_deref {
                            if bytes.get(scan + 1) == Some(&b']') {
                                found_end = Some((scan, scan + 2));
                                break;
                            }
                            return Err(CompileError::new(
                                asm_block.span,
                                "mismatched ']' in `[[...]]` asm operand",
                            ));
                        } else {
                            found_end = Some((scan, scan + 1));
                            break;
                        }
                    } else if bytes[scan] == b'\n' || bytes[scan] == b'[' {
                        return Err(CompileError::new(
                            asm_block.span,
                            "malformed `[...]` operand in `asm` block",
                        ));
                    }
                    scan += 1;
                }
                let Some((inner_end, bracket_end)) = found_end else {
                    return Err(CompileError::new(
                        asm_block.span,
                        "unclosed `[` operand in `asm` block",
                    ));
                };
                let inner = raw[inner_start..inner_end].trim();
                if let Some(slot_part) =
                    self.try_resolve_asm_slot(inner, double_deref, asm_block.span)?
                {
                    if bracket_start > raw_start {
                        parts.push(TypedAsmPart::Raw(raw[raw_start..bracket_start].to_string()));
                    }
                    parts.push(slot_part);
                    raw_start = bracket_end;
                }
                i = bracket_end;
            } else {
                i += 1;
            }
        }
        if raw_start < raw.len() {
            parts.push(TypedAsmPart::Raw(raw[raw_start..].to_string()));
        }
        Ok(parts)
    }

    pub(in crate::check) fn try_resolve_asm_slot(
        &self,
        inner: &str,
        double_deref: bool,
        span: Span,
    ) -> Result<Option<TypedAsmPart>, CompileError> {
        if inner.is_empty() {
            return Err(CompileError::new(span, "empty `[]` operand in `asm` block"));
        }
        // Raw TASM register/address forms (`[FP+off]`, `[PC-off]`, `[0]`, `[__sys_blk]`, `[__ro_f_0]`, etc.).
        if inner.starts_with("__")
            || inner == "FP"
            || inner == "PC"
            || inner.starts_with("FP+")
            || inner.starts_with("FP-")
            || inner.starts_with("PC+")
            || inner.starts_with("PC-")
            || inner.starts_with("fp9(")
            || inner.starts_with("fp27(")
            || inner.starts_with("abs9(")
            || inner.starts_with("abs27(")
            || inner.starts_with("rel9(")
            || inner.starts_with("rel27(")
            || inner.starts_with("rel(")
            || inner.starts_with(|c: char| c.is_ascii_digit() || c == '-')
        {
            return Ok(None);
        }

        // Parse `<ident> ('.' <ident>)* (('+' | '-') <int>)?`
        let (path_str, extra_off) = if let Some(pos) = inner.find(['+', '-']) {
            let sign = if inner.as_bytes()[pos] == b'-' {
                -1i64
            } else {
                1i64
            };
            let off_str = inner[pos + 1..].trim();
            let mag = off_str.parse::<i64>().map_err(|_| {
                CompileError::new(
                    span,
                    format!("invalid offset expression in `asm` operand `[{inner}]`"),
                )
            })?;
            (inner[..pos].trim(), sign * mag)
        } else {
            (inner, 0)
        };

        let mut segs = path_str.split('.').map(str::trim);
        let Some(base_name) = segs.next() else {
            return Err(CompileError::new(
                span,
                format!("invalid `asm` operand `[{inner}]`"),
            ));
        };
        let (root, is_global, mut cur_ty, is_indirect_param) =
            if let Some(entry) = self.lookup_local_only(base_name) {
                if !self.init.must_live.contains(&entry.id) {
                    return Err(CompileError::new(
                        span,
                        format!("variable '{base_name}' in `asm` may be uninitialized or moved"),
                    ));
                }
                let loc = &self.locals[entry.id.0];
                let ind = loc.is_param && (loc.is_var || loc.ty.is_composite());
                (entry.id, false, entry.ty, ind)
            } else if let Some(entry) = self.lookup_global(base_name, span)? {
                (entry.id, true, entry.ty, false)
            } else {
                return Err(CompileError::new(
                    span,
                    format!("unknown variable '{base_name}' in `asm` operand"),
                ));
            };

        let mut field_offset = 0i64;
        for fname in segs {
            let Type::Struct(sid) = cur_ty else {
                return Err(CompileError::new(
                    span,
                    format!(
                        "cannot access field '{fname}' on non-struct `{}` in `asm`",
                        self.checker.types.type_name(cur_ty)
                    ),
                ));
            };
            let sdef = &self.checker.types.structs[sid.0];
            let Some(fdef) = sdef.fields.iter().find(|f| f.name == fname) else {
                return Err(CompileError::new(
                    span,
                    format!("struct `{}` has no field '{fname}'", sdef.name),
                ));
            };
            if sdef.owner_mod != self.scope.mod_id && !fdef.is_pub {
                return Err(CompileError::new(
                    span,
                    format!("field '{fname}' of struct `{}` is private", sdef.name),
                ));
            }
            field_offset += i64::from(fdef.offset_trits);
            cur_ty = fdef.ty;
        }

        if double_deref && is_indirect_param && (field_offset + extra_off != 0) {
            return Err(CompileError::new(
                span,
                "cannot double-dereference `[arg.field]` with non-zero offset in `asm`; copy pointer to a local first",
            ));
        }

        if is_global {
            self.record_global_access(&(root, true).into(), true, span);
        }
        Ok(Some(TypedAsmPart::Slot {
            root,
            is_global,
            field_offset,
            double_deref,
            extra_trit_offset: extra_off,
        }))
    }
}
