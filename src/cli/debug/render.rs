use std::fs;
use std::io::Write;

use crate::btf::{DecodedFloat, FloatFormat, decode27, decode54};
use crate::core::{Trit, decode_balanced_int, trit_chars};
use crate::isa::{AddrDesc, Instruction, InstructionMode, Operand, QtyDesc, TargetDesc};
use crate::vm::Vm;

use super::super::symbols::SymbolMap;

pub(super) fn format_btf_value(decoded: DecodedFloat, format: FloatFormat) -> String {
    match decoded {
        DecodedFloat::Zero => "0.0".to_string(),
        DecodedFloat::Inf(s) => {
            if s < 0 {
                "-inf".to_string()
            } else {
                "+inf".to_string()
            }
        }
        DecodedFloat::NaN => "NaN".to_string(),
        DecodedFloat::Finite { sign, mag, exp } => {
            let frac_trits = format.precision() as i32 - 1;
            let val = (sign as f64) * (mag as f64) * 3.0_f64.powi(exp - frac_trits);
            if val.is_finite() {
                format!("{val}")
            } else if sign < 0 {
                "-inf".to_string()
            } else {
                "+inf".to_string()
            }
        }
    }
}

pub(super) fn format_typed_value(
    vm: &Vm,
    slot_addr: i64,
    width_trits: i64,
    indirect: bool,
    type_name: &str,
) -> String {
    if width_trits <= 0 {
        return "<zero-width>".to_string();
    }
    let val_addr = if indirect {
        let Ok(ptr_trits) = vm.inspect_memory(i128::from(slot_addr), 27) else {
            return format!("<unmapped ptr @ {slot_addr}>");
        };
        let Ok(ptr_val) = decode_balanced_int(&ptr_trits).and_then(|v| {
            i64::try_from(v)
                .ok()
                .ok_or(crate::core::CoreError::IntegerOutOfRange)
        }) else {
            return format!("<invalid ptr @ {slot_addr}>");
        };
        ptr_val
    } else {
        slot_addr
    };

    let Ok(w) = usize::try_from(width_trits) else {
        return format!("<invalid width {width_trits}>");
    };
    let Ok(trits) = vm.inspect_memory(i128::from(val_addr), w) else {
        return format!("<unmapped @ {val_addr}>");
    };

    match type_name {
        "i27" | "i9" | "i3" => match decode_balanced_int(&trits) {
            Ok(v) => format!("{v}"),
            Err(e) => format!("<invalid int: {e}>"),
        },
        "trit" => match decode_balanced_int(&trits) {
            Ok(-1) => "-1 (-)".to_string(),
            Ok(0) => "0 (0)".to_string(),
            Ok(1) => "1 (+)".to_string(),
            Ok(v) => format!("{v}"),
            Err(e) => format!("<invalid trit: {e}>"),
        },
        "bool" => match decode_balanced_int(&trits) {
            Ok(v) if v > 0 => "true".to_string(),
            Ok(v) if v < 0 => "false".to_string(),
            Ok(_) => "0 (false)".to_string(),
            Err(e) => format!("<invalid bool: {e}>"),
        },
        "f27" => {
            if let Ok(arr) = <[Trit; 27]>::try_from(trits.as_slice()) {
                format_btf_value(decode27(&arr), FloatFormat::Float27)
            } else {
                format!("<bad f27 width {}>", trits.len())
            }
        }
        "f54" => {
            if let Ok(arr) = <[Trit; 54]>::try_from(trits.as_slice()) {
                format_btf_value(decode54(&arr), FloatFormat::Float54)
            } else {
                format!("<bad f54 width {}>", trits.len())
            }
        }
        "string" => format_tril_string(vm, &trits),
        _ if type_name.starts_with('*') => match decode_balanced_int(&trits) {
            Ok(addr) => format!("{addr} ({type_name})"),
            Err(_) => format_trit_preview(&trits, val_addr),
        },
        _ => {
            if w <= 27
                && let Ok(v) = decode_balanced_int(&trits)
            {
                format!("{v} ({w}T)")
            } else {
                format_trit_preview(&trits, val_addr)
            }
        }
    }
}

fn format_tril_string(vm: &Vm, trits: &[Trit]) -> String {
    if trits.len() < 81 {
        return format!("<bad string header {}T>", trits.len());
    }
    let Ok(ptr) = decode_balanced_int(&trits[0..27]) else {
        return "<invalid string ptr>".to_string();
    };
    let Ok(len) = decode_balanced_int(&trits[27..54]) else {
        return "<invalid string len>".to_string();
    };
    if len == 0 {
        return "\"\" (len=0)".to_string();
    }
    if len < 0 {
        return format!("<negative string len {len}>");
    }
    let max_bytes = 256usize;
    let to_read = (len as usize).min(max_bytes);
    let Ok(byte_trits) = vm.inspect_memory(ptr, to_read * 9) else {
        return format!("<unmapped string buf @ {ptr}, len={len}>");
    };
    let mut bytes = Vec::with_capacity(to_read);
    for chunk in byte_trits.as_chunks::<9>().0 {
        let Ok(v) = decode_balanced_int(chunk) else {
            return format!("<invalid string byte @ {ptr}, len={len}>");
        };
        bytes.push((v as i64).clamp(0, 255) as u8);
    }
    let text = String::from_utf8_lossy(&bytes);
    if len as usize > max_bytes {
        format!("{text:?}... (len={len})")
    } else {
        format!("{text:?} (len={len})")
    }
}

fn format_trit_preview(trits: &[Trit], addr: i64) -> String {
    let preview_len = trits.len().min(27);
    let seq: String = trit_chars(&trits[..preview_len]).collect();
    if trits.len() > preview_len {
        format!("{seq}... ({}T @ {addr})", trits.len())
    } else {
        format!("{seq} ({}T @ {addr})", trits.len())
    }
}

pub(super) fn format_signed_offset(base: &str, offset: i64) -> String {
    if offset == 0 {
        base.to_string()
    } else if offset > 0 {
        format!("{base}+{offset}")
    } else {
        format!("{base}{offset}")
    }
}

fn format_addr(addr: AddrDesc, pc: i64, symbols: Option<&SymbolMap>) -> String {
    let inner = match addr {
        AddrDesc::Absolute27(v) | AddrDesc::IndirectAbsolute27(v) => {
            if let Some((name, 0)) = symbols.and_then(|s| s.resolve_function(v)) {
                format!("{v} /* {name} */")
            } else {
                format!("{v}")
            }
        }
        AddrDesc::Absolute9(v) | AddrDesc::IndirectAbsolute9(v) => format!("abs9({v})"),
        AddrDesc::PcRelative27(v) | AddrDesc::IndirectPcRelative27(v) => {
            let target = pc.saturating_add(v);
            if let Some((name, 0)) = symbols.and_then(|s| s.resolve_function(target)) {
                format!("{} /* {name} */", format_signed_offset("PC", v))
            } else {
                format_signed_offset("PC", v)
            }
        }
        AddrDesc::PcRelative9(v) | AddrDesc::IndirectPcRelative9(v) => {
            format_signed_offset("PC", i64::from(v))
        }
        AddrDesc::FpRelative27(v) | AddrDesc::IndirectFpRelative27(v) => {
            format_signed_offset("FP", v)
        }
        AddrDesc::FpRelative9(v) | AddrDesc::IndirectFpRelative9(v) => {
            format_signed_offset("FP", i64::from(v))
        }
    };
    let indirect = matches!(
        addr,
        AddrDesc::IndirectAbsolute27(_)
            | AddrDesc::IndirectAbsolute9(_)
            | AddrDesc::IndirectPcRelative27(_)
            | AddrDesc::IndirectPcRelative9(_)
            | AddrDesc::IndirectFpRelative9(_)
            | AddrDesc::IndirectFpRelative27(_)
    );
    if indirect {
        format!("[[{inner}]]")
    } else {
        format!("[{inner}]")
    }
}

pub(super) fn format_instruction(
    pc: i64,
    inst: &Instruction,
    _len: usize,
    symbols: Option<&SymbolMap>,
) -> String {
    let spec = inst.opcode.spec();
    let suffix = if matches!(inst.opcode.spec().group, crate::isa::OpcodeGroup::Float) {
        match inst.mode {
            InstructionMode::Float(FloatFormat::Float27) => ".f27",
            InstructionMode::Float(FloatFormat::Float54) => ".f54",
            InstructionMode::Int(_) => "",
        }
    } else if spec.has_width {
        match inst.mode {
            InstructionMode::Int(w) => match w {
                crate::core::Width::W1 => ".1",
                crate::core::Width::W3 => ".3",
                crate::core::Width::W9 => ".9",
                crate::core::Width::W27 => ".27",
            },
            InstructionMode::Float(_) => "",
        }
    } else {
        ""
    };

    let mut out = format!("{pc:>8}: {}{}", spec.mnemonic, suffix);
    for (i, op) in inst.operands.iter().enumerate() {
        out.push_str(if i == 0 { " " } else { ", " });
        match *op {
            Operand::Addr(a) => out.push_str(&format_addr(a, pc, symbols)),
            Operand::Target(TargetDesc::Next) => out.push_str("next"),
            Operand::Target(TargetDesc::Addr(a)) => {
                let s = format_addr(a, pc, symbols);
                out.push_str(
                    s.strip_prefix('[')
                        .and_then(|x| x.strip_suffix(']'))
                        .unwrap_or(&s),
                );
            }
            Operand::Quantity(QtyDesc::Imm9(v)) => {
                use std::fmt::Write;
                let _ = write!(out, "{v}");
            }
            Operand::Quantity(QtyDesc::Imm27(v)) => {
                use std::fmt::Write;
                let _ = write!(out, "{v}");
            }
            Operand::Quantity(QtyDesc::Indirect(a)) => out.push_str(&format_addr(a, pc, symbols)),
            Operand::Immediate(v) => {
                use std::fmt::Write;
                let _ = write!(out, "{v}");
            }
        }
    }
    out
}

pub(super) fn render_source_list(
    file: &str,
    center_line: u32,
    radius: u32,
    current_line: Option<u32>,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let Ok(text) = fs::read_to_string(file) else {
        return writeln!(out, "(cannot open source file '{file}')");
    };
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return writeln!(out, "(empty file '{file}')");
    }
    let start = center_line.saturating_sub(radius).max(1) as usize;
    let end = (center_line.saturating_add(radius) as usize).min(lines.len());
    writeln!(out, "{file}:")?;
    for ln in start..=end {
        let marker = if current_line == Some(ln as u32) {
            "=>"
        } else {
            "  "
        };
        writeln!(out, "{marker} {ln:>4} | {}", lines[ln - 1])?;
    }
    Ok(())
}
