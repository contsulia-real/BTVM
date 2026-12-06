use std::fmt::Write;

use btvm::btf::DecodedFloat;
use btvm::core::H;

use crate::ast::UnaryOp;
use crate::mir::*;
use crate::types::Type;

use super::Emitter;

impl<'a> Emitter<'a> {
    pub(super) fn emit_stmt(
        &mut self,
        func: &MirFunc,
        frame_locals: i64,
        probed_to: i64,
        stmt: &MirStmt,
    ) {
        match stmt {
            MirStmt::LifetimeStart(_) | MirStmt::SourceLine(_) => {}
            MirStmt::ConstString { dst, bytes } => {
                let data = if bytes.is_empty() {
                    (-H).to_string()
                } else {
                    self.intern_string(bytes)
                };
                let cap = if bytes.is_empty() { 0 } else { -1 };
                for (offset, value) in [
                    (0, data),
                    (27, bytes.len().to_string()),
                    (54, cap.to_string()),
                ] {
                    let field = self.resolve_place_addr(func, *dst, offset, 0);
                    writeln!(self.code, "    FILL.27 {field}, {value}, 1").unwrap();
                }
            }
            MirStmt::SysMemMap {
                sys_buf,
                dst_addr,
                dst_status,
                len_trits,
            } => {
                let [sys, a0, a1, a2, a3] = self.syscall_words(func, *sys_buf);
                let len = self.resolve_place_addr(func, *len_trits, 0, 0);
                writeln!(self.code, "    FILL.27 {sys}, 18, 1").unwrap();
                writeln!(self.code, "    FILL.27 {a0}, 0, 1").unwrap();
                writeln!(self.code, "    COPY {a1}, {len}, 27").unwrap();
                writeln!(self.code, "    FILL.27 {a2}, 4, 1").unwrap();
                writeln!(self.code, "    FILL.27 {a3}, 0, 1").unwrap();
                writeln!(self.code, "    SYSCALL {sys}, {sys}").unwrap();
                let addr = self.resolve_place_addr(func, *dst_addr, 0, 0);
                writeln!(self.code, "    COPY {addr}, {a0}, 27").unwrap();
                let status = self.resolve_place_addr(func, *dst_status, 0, 0);
                writeln!(self.code, "    COPY {status}, {sys}, 27").unwrap();
            }
            MirStmt::SysMemUnmap {
                sys_buf,
                addr,
                len_trits,
            } => {
                let [sys, a0, a1, a2, _] = self.syscall_words(func, *sys_buf);
                let data = self.resolve_place_addr(func, *addr, 0, 0);
                let len = self.resolve_place_addr(func, *len_trits, 0, 1);
                writeln!(self.code, "    FILL.27 {sys}, 19, 1").unwrap();
                writeln!(self.code, "    COPY {a0}, {data}, 27").unwrap();
                writeln!(self.code, "    COPY {a1}, {len}, 27").unwrap();
                writeln!(self.code, "    FILL.27 {a2}, 0, 2").unwrap();
                writeln!(self.code, "    SYSCALL {sys}, {sys}").unwrap();
            }
            MirStmt::StderrWriteAndTrap {
                sys_buf,
                data_addr,
                len,
                trap_code,
            } => {
                let [sys, a0, a1, a2, a3] = self.syscall_words(func, *sys_buf);
                let addr = self.resolve_place_addr(func, *data_addr, 0, 0);
                let n = self.resolve_place_addr(func, *len, 0, 1);
                writeln!(self.code, "    FILL.27 {sys}, 10, 1").unwrap();
                writeln!(self.code, "    FILL.27 {a0}, 2, 1").unwrap();
                writeln!(self.code, "    COPY {a1}, {addr}, 27").unwrap();
                writeln!(self.code, "    COPY {a2}, {n}, 27").unwrap();
                writeln!(self.code, "    FILL.27 {a3}, 0, 1").unwrap();
                writeln!(self.code, "    SYSCALL {sys}, {sys}").unwrap();
                writeln!(self.code, "    TRAP {trap_code}").unwrap();
            }
            MirStmt::CopyDynamic {
                dst_addr,
                src_addr,
                len_trits,
            } => {
                let dst = self.resolve_place_addr(func, *dst_addr, 0, 0);
                let src = self.resolve_place_addr(func, *src_addr, 0, 1);
                let len = self.resolve_place_addr(func, *len_trits, 0, 2);
                let copy = self.next_label("copy");
                let done = self.next_label("copy_done");
                writeln!(self.code, "    BRS.27 {len}, {copy}, {done}, {copy}").unwrap();
                writeln!(self.code, "{copy}:").unwrap();
                // Materialize pointer values so projected indirect headers do not
                // require more levels of indirection than TASM supports.
                let dst_ptr = self.scratch_w27(func);
                let src_ptr = self.scratch_loop(func);
                writeln!(self.code, "    COPY {dst_ptr}, {dst}, 27").unwrap();
                writeln!(self.code, "    COPY {src_ptr}, {src}, 27").unwrap();
                writeln!(self.code, "    COPY [{dst_ptr}], [{src_ptr}], {len}").unwrap();
                writeln!(self.code, "{done}:").unwrap();
            }
            MirStmt::DynamicBoundsCheck { index, len } => {
                let idx = self.resolve_place_addr(func, *index, 0, 0);
                let len = self.resolve_place_addr(func, *len, 0, 1);
                let check = self.next_label("bounds");
                let fault = self.next_label("bounds_fault");
                let ok = self.next_label("bounds_ok");
                writeln!(self.code, "    BRS.27 {idx}, {fault}, {check}, {check}").unwrap();
                writeln!(self.code, "{check}:").unwrap();
                writeln!(
                    self.code,
                    "    BRCMP.27 {idx}, {len}, {ok}, {fault}, {fault}"
                )
                .unwrap();
                writeln!(self.code, "{fault}:").unwrap();
                writeln!(self.code, "    TRAP -1").unwrap();
                writeln!(self.code, "{ok}:").unwrap();
            }
            MirStmt::AddrOf { dst, src } => {
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                self.emit_addr_of(func, &d, *src);
            }
            MirStmt::DynamicIndexAddr {
                dst_ptr: dst,
                data_addr: ptr,
                index: count,
                stride_trits,
            }
            | MirStmt::PtrOffset {
                dst,
                ptr,
                count,
                stride_trits,
            } => {
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let p = self.resolve_place_addr(func, *ptr, 0, 1);
                if *stride_trits == 0 {
                    if dst != ptr {
                        writeln!(self.code, "    COPY {d}, {p}, 27").unwrap();
                    }
                } else {
                    let c = self.resolve_place_addr(func, *count, 0, 2);
                    let t_const = self.scratch_const(func);
                    let t_w27 = self.scratch_w27(func);
                    writeln!(self.code, "    FILL.27 {t_const}, {stride_trits}, 1").unwrap();
                    writeln!(self.code, "    MUL.27 {t_w27}, {c}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {d}, {p}, {t_w27}, 1").unwrap();
                }
            }
            MirStmt::AsmBlock { parts, .. } => {
                let mut rendered = String::new();
                for part in parts {
                    match part {
                        MirAsmPart::Raw(text) => rendered.push_str(text),
                        MirAsmPart::PlaceAddr(place) => {
                            let s = self.resolve_place_addr(func, *place, 0, 0);
                            rendered.push_str(&s);
                        }
                        MirAsmPart::IndirectPtrPlace(place) => {
                            let inner = self.resolve_place_addr(func, *place, 0, 0);
                            rendered.push('[');
                            rendered.push_str(&inner);
                            rendered.push(']');
                        }
                    }
                }
                for line in rendered.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        writeln!(self.code, "    {trimmed}").unwrap();
                    }
                }
            }
            MirStmt::BoundsCheck { index, len } => {
                if *len == 0 {
                    writeln!(self.code, "    TRAP 1").unwrap();
                    return;
                }
                let idx = self.resolve_place_addr(func, *index, 0, 0);
                let t_const = self.scratch_const(func);
                let nonneg_lbl = self.next_label("bnd_nonneg");
                let ok_lbl = self.next_label("bnd_ok");
                let oob_lbl = self.next_label("bnd_oob");
                writeln!(
                    self.code,
                    "    BRS.27 {idx}, {oob_lbl}, {nonneg_lbl}, {nonneg_lbl}"
                )
                .unwrap();
                writeln!(self.code, "{nonneg_lbl}:").unwrap();
                writeln!(self.code, "    FILL.27 {t_const}, {len}, 1").unwrap();
                writeln!(
                    self.code,
                    "    BRCMP.27 {idx}, {t_const}, {ok_lbl}, {oob_lbl}, {oob_lbl}"
                )
                .unwrap();
                writeln!(self.code, "{oob_lbl}:").unwrap();
                writeln!(self.code, "    TRAP 1").unwrap();
                writeln!(self.code, "{ok_lbl}:").unwrap();
            }
            MirStmt::IndexAddr {
                dst_ptr,
                base,
                index,
                stride_trits,
            } => {
                let d_ptr = self.resolve_place_addr(func, *dst_ptr, 0, 0);
                self.emit_addr_of(func, &d_ptr, *base);
                if *stride_trits > 0 {
                    let idx = self.resolve_place_addr(func, *index, 0, 1);
                    let t_const = self.scratch_const(func);
                    let t_w27 = self.scratch_w27(func);
                    writeln!(self.code, "    FILL.27 {t_const}, {stride_trits}, 1").unwrap();
                    writeln!(self.code, "    MUL.27 {t_w27}, {idx}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {d_ptr}, {d_ptr}, {t_w27}, 1").unwrap();
                }
            }
            MirStmt::ConstInt { dst, value } => {
                let w = self.mir.types.width_trits(dst.ty);
                let addr = self.resolve_place_addr(func, *dst, 0, 0);
                writeln!(self.code, "    FILL.{w} {addr}, {value}, 1").unwrap();
            }
            MirStmt::ConstTrit { dst, value } => {
                let addr = self.resolve_place_addr(func, *dst, 0, 0);
                writeln!(self.code, "    FILL.1 {addr}, {value}, 1").unwrap();
            }
            MirStmt::ConstBool { dst, value } => {
                let v = if *value { 1 } else { -1 };
                let addr = self.resolve_place_addr(func, *dst, 0, 0);
                writeln!(self.code, "    FILL.1 {addr}, {v}, 1").unwrap();
            }
            MirStmt::ConstFloat { dst, value } => {
                let w = self.mir.types.width_trits(dst.ty);
                let addr = self.resolve_place_addr(func, *dst, 0, 0);
                if *value == DecodedFloat::Zero {
                    writeln!(self.code, "    FILL.1 {addr}, 0, {w}").unwrap();
                } else {
                    let ro = self.intern_float(*value, dst.ty);
                    writeln!(self.code, "    COPY {addr}, [{ro}], {w}").unwrap();
                }
            }
            MirStmt::ZeroRange {
                dst,
                offset_trits,
                len_trits,
            } => {
                if *len_trits > 0 {
                    let addr = self.resolve_place_addr(func, *dst, *offset_trits, 0);
                    writeln!(self.code, "    FILL.1 {addr}, 0, {len_trits}").unwrap();
                }
            }
            MirStmt::Copy { dst, src } | MirStmt::BoolToTrit { dst, src } => {
                let w = self.mir.types.width_trits(dst.ty);
                if dst != src && w > 0 {
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    let s = self.resolve_place_addr(func, *src, 0, 1);
                    writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                }
            }
            MirStmt::WidenInt { dst, src } => {
                let from_w = i64::from(self.mir.types.width_trits(src.ty));
                let to_w = i64::from(self.mir.types.width_trits(dst.ty));
                let d0 = self.resolve_place_addr(func, *dst, 0, 0);
                let s0 = self.resolve_place_addr(func, *src, 0, 1);
                if dst != src {
                    writeln!(self.code, "    COPY {d0}, {s0}, {from_w}").unwrap();
                }
                let d_tail = self.resolve_place_addr(func, *dst, from_w, 0);
                writeln!(self.code, "    FILL.1 {d_tail}, 0, {}", to_w - from_w).unwrap();
            }
            MirStmt::NarrowInt { dst, src } => {
                let w = self.mir.types.width_trits(dst.ty);
                if dst != src && w > 0 {
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    let s = self.resolve_place_addr(func, *src, 0, 1);
                    writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                }
            }
            MirStmt::IntToFloat { dst, src } => {
                let suffix = self.mir.types.width_trits(dst.ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let from_w = i64::from(self.mir.types.width_trits(src.ty));
                if from_w == 27 {
                    let s = self.resolve_place_addr(func, *src, 0, 1);
                    writeln!(self.code, "    ITOF.{suffix} {d}, {s}, 1").unwrap();
                } else {
                    let s0 = self.resolve_place_addr(func, *src, 0, 1);
                    let w0 = self.scratch_w27(func);
                    let w_tail = self.scratch_w27_plus(func, from_w);
                    writeln!(self.code, "    COPY {w0}, {s0}, {from_w}").unwrap();
                    writeln!(self.code, "    FILL.1 {w_tail}, 0, {}", 27 - from_w).unwrap();
                    writeln!(self.code, "    ITOF.{suffix} {d}, {w0}, 1").unwrap();
                }
            }
            MirStmt::FloatToInt { dst, src } => {
                let f_suffix = self.mir.types.width_trits(src.ty);
                let s = self.resolve_place_addr(func, *src, 0, 1);
                let to_w = self.mir.types.width_trits(dst.ty);
                if to_w == 27 {
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    writeln!(self.code, "    FTOI.{f_suffix} {d}, {s}, 1").unwrap();
                } else {
                    let w0 = self.scratch_w27(func);
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    writeln!(self.code, "    FTOI.{f_suffix} {w0}, {s}, 1").unwrap();
                    writeln!(self.code, "    COPY {d}, {w0}, {to_w}").unwrap();
                }
            }
            MirStmt::FloatCvt { dst, src } => {
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let s = self.resolve_place_addr(func, *src, 0, 1);
                let op = match (src.ty, dst.ty) {
                    (Type::F27, Type::F54) => "FCVT.27to54",
                    (Type::F54, Type::F27) => "FCVT.54to27",
                    _ => unreachable!("invalid float conversion"),
                };
                writeln!(self.code, "    {op} {d}, {s}, 1").unwrap();
            }
            MirStmt::Unary { dst, op, src } => {
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let s = self.resolve_place_addr(func, *src, 0, 1);
                match op {
                    UnaryOp::Neg => {
                        let w = self.mir.types.width_trits(src.ty);
                        if src.ty.is_float() {
                            writeln!(self.code, "    FNEG.{w} {d}, {s}, 1").unwrap();
                        } else {
                            writeln!(self.code, "    NEG.{w} {d}, {s}, 1").unwrap();
                        }
                    }
                    UnaryOp::NotBool | UnaryOp::NotTrit => {
                        writeln!(self.code, "    NOT {d}, {s}, 1").unwrap();
                    }
                    UnaryOp::Deref => unreachable!("deref lowered via IndirectLocal"),
                }
            }
            MirStmt::Cmp3 { dst, lhs, rhs } => {
                let w = self.mir.types.width_trits(lhs.ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let l = self.resolve_place_addr(func, *lhs, 0, 1);
                let r = self.resolve_place_addr(func, *rhs, 0, 2);
                writeln!(self.code, "    CMP.{w} {d}, {l}, {r}, 1").unwrap();
            }
            MirStmt::Binary { dst, op, lhs, rhs } => {
                self.emit_binary(func, *dst, *op, *lhs, *rhs);
            }
            MirStmt::VecFillConstInt { .. }
            | MirStmt::VecFillConstTrit { .. }
            | MirStmt::VecFillConstBool { .. }
            | MirStmt::VecRepeatCopy { .. }
            | MirStmt::VecUnary { .. }
            | MirStmt::VecBinary { .. }
            | MirStmt::VecSum { .. }
            | MirStmt::ListSum { .. }
            | MirStmt::VecDot { .. }
            | MirStmt::VecTDot { .. }
            | MirStmt::VecSelect3 { .. } => self.emit_vec_stmt(func, stmt),
            MirStmt::VtableAddr { .. }
            | MirStmt::FuncAddr { .. }
            | MirStmt::IfaceCall { .. }
            | MirStmt::ClosureCall { .. }
            | MirStmt::Call { .. } => {
                self.emit_call_stmt(func, frame_locals, probed_to, stmt);
            }
        }
    }
}
