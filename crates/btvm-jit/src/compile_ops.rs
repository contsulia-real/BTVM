//! Instruction-level Cranelift IR lowering helpers.

use std::mem::offset_of;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{I8, I64};
use cranelift_codegen::ir::{InstBuilder, Value};

use crate::compile::LowerCtx;
use crate::ir::{
    JitAddr, JitBinOp, JitExitKind, JitOp, JitOpKind, JitRelOp, JitTritOp, JitUnOp, JitWidth,
};
use crate::slots::AliasCheck;
use crate::trampoline::HostVtable;

fn host_write_checked(
    lctx: &mut LowerCtx<'_, '_>,
    addr: Value,
    width: u8,
    val: Value,
    on_fail_pc: i64,
) {
    let w8 = lctx.iconst8(i64::from(width));
    let args = [lctx.ctx_val, addr, w8, val];
    let ok = lctx
        .call_vtable(
            "write_checked",
            offset_of!(HostVtable, write_checked),
            &[lctx.ptr_ty, I64, I8, I64],
            Some(I8),
            &args,
        )
        .unwrap();
    let z = lctx.iconst8(0);
    let fail = lctx.builder.ins().icmp(IntCC::Equal, ok, z);
    let fail_bb = lctx.builder.create_block();
    let ok_bb = lctx.builder.create_block();
    lctx.builder.ins().brif(fail, fail_bb, &[], ok_bb, &[]);
    lctx.builder.switch_to_block(fail_bb);
    lctx.builder.seal_block(fail_bb);
    let pc_v = lctx.iconst64(on_fail_pc);
    lctx.emit_exit(JitExitKind::Fallback, pc_v, true);
    lctx.builder.switch_to_block(ok_bb);
    lctx.builder.seal_block(ok_bb);
}

fn emit_bad_overlap_guard(
    lctx: &mut LowerCtx<'_, '_>,
    d: Value,
    dw: i64,
    s: Value,
    sw: i64,
    allow_equal: bool,
    on_fail_pc: i64,
) {
    let d_end = lctx.builder.ins().iadd_imm_s(d, dw);
    let s_end = lctx.builder.ins().iadd_imm_s(s, sw);
    let o1 = lctx.builder.ins().icmp(IntCC::SignedLessThan, d, s_end);
    let o2 = lctx.builder.ins().icmp(IntCC::SignedLessThan, s, d_end);
    let mut bad = lctx.builder.ins().band(o1, o2);
    if allow_equal && dw == sw {
        let neq = lctx.builder.ins().icmp(IntCC::NotEqual, d, s);
        bad = lctx.builder.ins().band(bad, neq);
    }
    let fail_bb = lctx.builder.create_block();
    let ok_bb = lctx.builder.create_block();
    lctx.builder.ins().brif(bad, fail_bb, &[], ok_bb, &[]);
    lctx.builder.switch_to_block(fail_bb);
    lctx.builder.seal_block(fail_bb);
    let pc_v = lctx.iconst64(on_fail_pc);
    lctx.emit_exit(JitExitKind::Fallback, pc_v, true);
    lctx.builder.switch_to_block(ok_bb);
    lctx.builder.seal_block(ok_bb);
}

fn emit_alias_guarded_call(
    lctx: &mut LowerCtx<'_, '_>,
    raw_dst: JitAddr,
    d_addr: Value,
    dw: i64,
    is_write: bool,
    on_fail_pc: i64,
    invoke: impl Fn(&mut LowerCtx<'_, '_>) -> Value,
) {
    let ok = match lctx.slots.alias_check_kind(raw_dst, dw, is_write) {
        AliasCheck::None => invoke(lctx),
        AliasCheck::Always => {
            lctx.emit_flush_slots();
            let r = invoke(lctx);
            lctx.emit_reload_slots();
            r
        }
        kind => {
            if let Some(cond) = lctx.build_overlap_cond_kind(d_addr, dw, kind) {
                let ov_bb = lctx.builder.create_block();
                let fast_bb = lctx.builder.create_block();
                let merge_bb = lctx.builder.create_block();
                lctx.builder.append_block_param(merge_bb, I8);
                lctx.builder.ins().brif(cond, ov_bb, &[], fast_bb, &[]);

                lctx.builder.switch_to_block(fast_bb);
                lctx.builder.seal_block(fast_bb);
                let r_fast = invoke(lctx);
                lctx.builder.ins().jump(merge_bb, &[r_fast.into()]);

                lctx.builder.switch_to_block(ov_bb);
                lctx.builder.seal_block(ov_bb);
                lctx.emit_flush_slots();
                let r_ov = invoke(lctx);
                lctx.emit_reload_slots();
                lctx.builder.ins().jump(merge_bb, &[r_ov.into()]);

                lctx.builder.switch_to_block(merge_bb);
                lctx.builder.seal_block(merge_bb);
                lctx.builder.block_params(merge_bb)[0]
            } else {
                invoke(lctx)
            }
        }
    };

    let z = lctx.iconst8(0);
    let fail = lctx.builder.ins().icmp(IntCC::Equal, ok, z);
    let fail_bb = lctx.builder.create_block();
    let ok_bb = lctx.builder.create_block();
    lctx.builder.ins().brif(fail, fail_bb, &[], ok_bb, &[]);
    lctx.builder.switch_to_block(fail_bb);
    lctx.builder.seal_block(fail_bb);
    let pc_v = lctx.iconst64(on_fail_pc);
    lctx.emit_exit(JitExitKind::Fallback, pc_v, true);
    lctx.builder.switch_to_block(ok_bb);
    lctx.builder.seal_block(ok_bb);
}

fn write_dst(
    lctx: &mut LowerCtx<'_, '_>,
    dst: JitAddr,
    width: JitWidth,
    val: Value,
    on_fail_pc: i64,
    prechecked: Option<Value>,
) {
    if width == JitWidth::W27
        && let Some(idx) = lctx.slots.get(dst)
    {
        lctx.builder.def_var(lctx.slot_vars[idx], val);
        return;
    }
    let addr = prechecked.unwrap_or_else(|| lctx.resolve_addr(dst, on_fail_pc));
    let is_ind = matches!(dst, JitAddr::IndAbs(_) | JitAddr::IndFp(_));
    if is_ind {
        let w8 = lctx.iconst8(width.trits());
        emit_alias_guarded_call(lctx, dst, addr, width.trits(), true, on_fail_pc, |c| {
            let args = [c.ctx_val, addr, w8, val];
            c.call_vtable(
                "write_checked",
                offset_of!(HostVtable, write_checked),
                &[c.ptr_ty, I64, I8, I64],
                Some(I8),
                &args,
            )
            .unwrap()
        });
    } else {
        host_write_checked(lctx, addr, width as u8, val, on_fail_pc);
    }
}

pub(crate) fn emit_op(lctx: &mut LowerCtx<'_, '_>, bb_idx: usize, op: JitOp) -> bool {
    let pc = op.pc;
    match op.kind {
        JitOpKind::Nop => {
            lctx.emit_step_inc();
            false
        }
        JitOpKind::Halt => {
            lctx.emit_step_inc();
            let pc_v = lctx.iconst64(pc);
            lctx.emit_exit(JitExitKind::Halt, pc_v, true);
            true
        }
        JitOpKind::Fallback => {
            let pc_v = lctx.iconst64(pc);
            lctx.emit_exit(JitExitKind::Fallback, pc_v, true);
            true
        }
        JitOpKind::GetFp { dst } => {
            let fp = lctx.builder.use_var(lctx.fp_var);
            write_dst(lctx, dst, JitWidth::W27, fp, pc, None);
            lctx.emit_step_inc();
            false
        }
        JitOpKind::SetFp { frame } => {
            let new_fp = lctx.resolve_addr(frame, pc);
            lctx.check_address_bounds(new_fp, pc);
            if lctx.slots.fp_bounds.is_none() {
                lctx.builder.def_var(lctx.fp_var, new_fp);
                lctx.emit_step_inc();
                false
            } else {
                lctx.emit_flush_slots();
                lctx.builder.def_var(lctx.fp_var, new_fp);
                lctx.emit_step_inc();
                let next_v = lctx.iconst64(op.next_pc);
                lctx.emit_exit(JitExitKind::Branch, next_v, false);
                true
            }
        }
        JitOpKind::Fill1 { width, dst, imm } => {
            let val = lctx.iconst64(imm);
            write_dst(lctx, dst, width, val, pc, None);
            lctx.emit_step_inc();
            false
        }
        JitOpKind::Not1 { dst, src } => {
            let v = lctx.read_operand(src, JitWidth::W1, pc);
            let neg = lctx.builder.ins().ineg(v);
            write_dst(lctx, dst, JitWidth::W1, neg, pc, None);
            lctx.emit_step_inc();
            false
        }
        JitOpKind::TritBin1 { op: top, dst, a, b } => {
            let va = lctx.read_operand(a, JitWidth::W1, pc);
            let vb = lctx.read_operand(b, JitWidth::W1, pc);
            let res = match top {
                JitTritOp::And => lctx.builder.ins().smin(va, vb),
                JitTritOp::Or => lctx.builder.ins().smax(va, vb),
                JitTritOp::Xor => {
                    let s = lctx.builder.ins().iadd(va, vb);
                    lctx.wrap_balanced(s, JitWidth::W1)
                }
            };
            write_dst(lctx, dst, JitWidth::W1, res, pc, None);
            lctx.emit_step_inc();
            false
        }
        JitOpKind::CopySmall { dst, src, len } => {
            if let Some(w) = match len {
                1 => Some(JitWidth::W1),
                3 => Some(JitWidth::W3),
                9 => Some(JitWidth::W9),
                27 => Some(JitWidth::W27),
                _ => None,
            } {
                let v = lctx.read_operand(src, w, pc);
                write_dst(lctx, dst, w, v, pc, None);
                lctx.emit_step_inc();
                return false;
            }
            let d = lctx.resolve_addr(dst, pc);
            let s = lctx.resolve_addr(src, pc);
            lctx.emit_read_alias_flush(src, s, i64::from(len));
            emit_alias_guarded_call(lctx, dst, d, i64::from(len), true, pc, |c| {
                let l8 = c.iconst8(i64::from(len));
                let args = [c.ctx_val, d, s, l8];
                c.call_vtable(
                    "copy_small_checked",
                    offset_of!(HostVtable, copy_small_checked),
                    &[c.ptr_ty, I64, I64, I8],
                    Some(I8),
                    &args,
                )
                .unwrap()
            });
            lctx.emit_step_inc();
            false
        }
        JitOpKind::IntBin1 {
            op: bop,
            width,
            dst,
            a,
            b,
        } => {
            let both_ok = width == JitWidth::W27
                && lctx.slots.get(dst).is_some()
                && lctx.slots.get(a).is_some()
                && lctx.slots.get(b).is_some();
            if both_ok {
                let va = lctx.read_operand(a, width, pc);
                let vb = lctx.read_operand(b, width, pc);
                let res = emit_int_binop(lctx, bop, width, va, vb, pc);
                write_dst(lctx, dst, width, res, pc, None);
            } else {
                let wt = width.trits();
                let d = lctx.resolve_addr(dst, pc);
                let pa = lctx.resolve_addr(a, pc);
                let pb = lctx.resolve_addr(b, pc);
                emit_bad_overlap_guard(lctx, d, wt, pa, wt, true, pc);
                emit_bad_overlap_guard(lctx, d, wt, pb, wt, true, pc);
                let va = lctx.read_operand(a, width, pc);
                let vb = lctx.read_operand(b, width, pc);
                let res = emit_int_binop(lctx, bop, width, va, vb, pc);
                write_dst(lctx, dst, width, res, pc, Some(d));
            }
            lctx.emit_step_inc();
            false
        }
        JitOpKind::IntUn1 {
            op: uop,
            width,
            dst,
            a,
        } => {
            let sw = width.trits();
            let dw = if uop == JitUnOp::Sign {
                JitWidth::W1
            } else {
                width
            };
            let fast = width == JitWidth::W27
                && dw == JitWidth::W27
                && lctx.slots.get(dst).is_some()
                && lctx.slots.get(a).is_some();
            let d_pre = if fast {
                None
            } else {
                let d = lctx.resolve_addr(dst, pc);
                let pa = lctx.resolve_addr(a, pc);
                emit_bad_overlap_guard(lctx, d, dw.trits(), pa, sw, dw.trits() == sw, pc);
                Some(d)
            };
            let va = lctx.read_operand(a, width, pc);
            let res = match uop {
                JitUnOp::Neg => lctx.builder.ins().ineg(va),
                JitUnOp::Abs => lctx.builder.ins().iabs(va),
                JitUnOp::Sign => {
                    let z = lctx.iconst64(0);
                    emit_cmp3(lctx, va, z)
                }
            };
            write_dst(lctx, dst, dw, res, pc, d_pre);
            lctx.emit_step_inc();
            false
        }
        JitOpKind::Rel1 {
            op: rop,
            width,
            dst,
            a,
            b,
        } => {
            let w = width.trits();
            let d = lctx.resolve_addr(dst, pc);
            let pa = lctx.resolve_addr(a, pc);
            let pb = lctx.resolve_addr(b, pc);
            if w > 1 {
                emit_bad_overlap_guard(lctx, d, 1, pa, w, false, pc);
                emit_bad_overlap_guard(lctx, d, 1, pb, w, false, pc);
            }
            let va = lctx.read_operand(a, width, pc);
            let vb = lctx.read_operand(b, width, pc);
            let res = match rop {
                JitRelOp::Cmp => emit_cmp3(lctx, va, vb),
                JitRelOp::Eq => {
                    let eq = lctx.builder.ins().icmp(IntCC::Equal, va, vb);
                    let pos = lctx.iconst64(1);
                    let neg = lctx.iconst64(-1);
                    lctx.builder.ins().select(eq, pos, neg)
                }
            };
            write_dst(lctx, dst, JitWidth::W1, res, pc, Some(d));
            lctx.emit_step_inc();
            false
        }
        JitOpKind::FloatOp {
            op: fop,
            fmt_a,
            fmt_b,
            dst,
            a,
            b,
        } => {
            let fw = |f: u8| if f == 0 { 27i64 } else { 54i64 };
            use crate::ir::JitFloatOpCode::*;
            let dw = match fop {
                Ftoi => 27,
                Fclass => 3,
                Fcvt => fw(fmt_b),
                _ => fw(fmt_a),
            };
            let aw = if fop == Itof { 27 } else { fw(fmt_a) };
            let d = lctx.resolve_addr(dst, pc);
            let pa = lctx.resolve_addr(a, pc);
            let pb = b.map(|ba| lctx.resolve_addr(ba, pc));
            lctx.emit_read_alias_flush(a, pa, aw);
            if let (Some(ba), Some(pbv)) = (b, pb) {
                lctx.emit_read_alias_flush(ba, pbv, fw(fmt_a));
            }
            emit_alias_guarded_call(lctx, dst, d, dw, true, pc, |c| {
                let op8 = c.iconst8(i64::from(fop as u8));
                let fa8 = c.iconst8(i64::from(fmt_a));
                let fb8 = c.iconst8(i64::from(fmt_b));
                let (bv, hb) = match pb {
                    Some(v) => (v, 1i64),
                    None => (c.iconst64(0), 0i64),
                };
                let hb8 = c.iconst8(hb);
                let args = [c.ctx_val, op8, fa8, fb8, d, pa, bv, hb8];
                c.call_vtable(
                    "float_op",
                    offset_of!(HostVtable, float_op),
                    &[c.ptr_ty, I8, I8, I8, I64, I64, I64, I8],
                    Some(I8),
                    &args,
                )
                .unwrap()
            });
            lctx.emit_step_inc();
            false
        }
        JitOpKind::Fcmp1 {
            fmt,
            rel,
            ord,
            a,
            b,
        } => {
            let w = if fmt == 0 { 27i64 } else { 54i64 };
            let r_addr = lctx.resolve_addr(rel, pc);
            let o_addr = lctx.resolve_addr(ord, pc);
            let pa = lctx.resolve_addr(a, pc);
            let pb = lctx.resolve_addr(b, pc);
            lctx.emit_read_alias_flush(a, pa, w);
            lctx.emit_read_alias_flush(b, pb, w);

            let fmt8 = lctx.iconst8(i64::from(fmt));
            let invoke_fcmp = |c: &mut LowerCtx<'_, '_>| -> Value {
                let args = [c.ctx_val, fmt8, r_addr, o_addr, pa, pb];
                c.call_vtable(
                    "fcmp_op",
                    offset_of!(HostVtable, fcmp_op),
                    &[c.ptr_ty, I8, I64, I64, I64, I64],
                    Some(I8),
                    &args,
                )
                .unwrap()
            };
            let k_rel = lctx.slots.alias_check_kind(rel, 1, true);
            let k_ord = lctx.slots.alias_check_kind(ord, 1, true);
            let ok = if k_rel == AliasCheck::None && k_ord == AliasCheck::None {
                invoke_fcmp(lctx)
            } else if k_rel == AliasCheck::Always || k_ord == AliasCheck::Always {
                lctx.emit_flush_slots();
                let r = invoke_fcmp(lctx);
                lctx.emit_reload_slots();
                r
            } else {
                let c_rel = lctx.build_overlap_cond_kind(r_addr, 1, k_rel);
                let c_ord = lctx.build_overlap_cond_kind(o_addr, 1, k_ord);
                let ov = match (c_rel, c_ord) {
                    (Some(x), Some(y)) => Some(lctx.builder.ins().bor(x, y)),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    (None, None) => None,
                };
                if let Some(cond) = ov {
                    let ov_bb = lctx.builder.create_block();
                    let fast_bb = lctx.builder.create_block();
                    let merge_bb = lctx.builder.create_block();
                    lctx.builder.append_block_param(merge_bb, I8);
                    lctx.builder.ins().brif(cond, ov_bb, &[], fast_bb, &[]);

                    lctx.builder.switch_to_block(fast_bb);
                    lctx.builder.seal_block(fast_bb);
                    let r_fast = invoke_fcmp(lctx);
                    lctx.builder.ins().jump(merge_bb, &[r_fast.into()]);

                    lctx.builder.switch_to_block(ov_bb);
                    lctx.builder.seal_block(ov_bb);
                    lctx.emit_flush_slots();
                    let r_ov = invoke_fcmp(lctx);
                    lctx.emit_reload_slots();
                    lctx.builder.ins().jump(merge_bb, &[r_ov.into()]);

                    lctx.builder.switch_to_block(merge_bb);
                    lctx.builder.seal_block(merge_bb);
                    lctx.builder.block_params(merge_bb)[0]
                } else {
                    invoke_fcmp(lctx)
                }
            };
            let z = lctx.iconst8(0);
            let fail = lctx.builder.ins().icmp(IntCC::Equal, ok, z);
            let fail_bb = lctx.builder.create_block();
            let ok_bb = lctx.builder.create_block();
            lctx.builder.ins().brif(fail, fail_bb, &[], ok_bb, &[]);
            lctx.builder.switch_to_block(fail_bb);
            lctx.builder.seal_block(fail_bb);
            let pc_v = lctx.iconst64(pc);
            lctx.emit_exit(JitExitKind::Fallback, pc_v, true);
            lctx.builder.switch_to_block(ok_bb);
            lctx.builder.seal_block(ok_bb);
            lctx.emit_step_inc();
            false
        }
        JitOpKind::Jmp { target } => {
            let direct = match target {
                JitAddr::Abs(t) => {
                    lctx.emit_step_inc();
                    Some(t)
                }
                _ => None,
            };
            lctx.emit_jump_target(target, bb_idx, pc, direct);
            true
        }
        JitOpKind::Jal { dst, target } => {
            let t = lctx.resolve_addr(target, pc);
            if !matches!(target, JitAddr::Abs(_)) {
                lctx.check_address_bounds(t, pc);
            }
            let ret_v = lctx.iconst64(op.next_pc);
            write_dst(lctx, dst, JitWidth::W27, ret_v, pc, None);
            if let JitAddr::Abs(tpc) = target {
                lctx.emit_step_inc();
                lctx.emit_jump_target(target, bb_idx, pc, Some(tpc));
            } else {
                lctx.emit_step_inc();
                lctx.emit_exit(JitExitKind::Branch, t, true);
            }
            true
        }
        JitOpKind::Br3 { cond, targets } => {
            let v = lctx.read_operand(cond, JitWidth::W1, pc);
            let z = lctx.iconst64(0);
            emit_3way_branch(lctx, bb_idx, pc, v, z, targets);
            true
        }
        JitOpKind::Brs {
            width,
            cond,
            targets,
        } => {
            let v = lctx.read_operand(cond, width, pc);
            let z = lctx.iconst64(0);
            emit_3way_branch(lctx, bb_idx, pc, v, z, targets);
            true
        }
        JitOpKind::BrCmp {
            width,
            a,
            b,
            targets,
        } => {
            let va = lctx.read_operand(a, width, pc);
            let vb = lctx.read_operand(b, width, pc);
            emit_3way_branch(lctx, bb_idx, pc, va, vb, targets);
            true
        }
    }
}

fn emit_int_binop(
    lctx: &mut LowerCtx<'_, '_>,
    op: JitBinOp,
    width: JitWidth,
    va: Value,
    vb: Value,
    on_fail_pc: i64,
) -> Value {
    match op {
        JitBinOp::Add => {
            let s = lctx.builder.ins().iadd(va, vb);
            lctx.wrap_balanced(s, width)
        }
        JitBinOp::Sub => {
            let d = lctx.builder.ins().isub(va, vb);
            lctx.wrap_balanced(d, width)
        }
        JitBinOp::Mul => lctx.mul_mod(va, vb, width),
        JitBinOp::Div | JitBinOp::Rem => {
            let z = lctx.iconst64(0);
            let is_zero = lctx.builder.ins().icmp(IntCC::Equal, vb, z);
            let fail_bb = lctx.builder.create_block();
            let ok_bb = lctx.builder.create_block();
            lctx.builder.ins().brif(is_zero, fail_bb, &[], ok_bb, &[]);
            lctx.builder.switch_to_block(fail_bb);
            lctx.builder.seal_block(fail_bb);
            let pc_v = lctx.iconst64(on_fail_pc);
            lctx.emit_exit(JitExitKind::Fallback, pc_v, true);
            lctx.builder.switch_to_block(ok_bb);
            lctx.builder.seal_block(ok_bb);
            if op == JitBinOp::Div {
                lctx.builder.ins().sdiv(va, vb)
            } else {
                lctx.builder.ins().srem(va, vb)
            }
        }
    }
}

fn emit_cmp3(lctx: &mut LowerCtx<'_, '_>, a: Value, b: Value) -> Value {
    let gt = lctx.builder.ins().icmp(IntCC::SignedGreaterThan, a, b);
    let lt = lctx.builder.ins().icmp(IntCC::SignedLessThan, a, b);
    let pos = lctx.iconst64(1);
    let neg = lctx.iconst64(-1);
    let z = lctx.iconst64(0);
    let s1 = lctx.builder.ins().select(lt, neg, z);
    lctx.builder.ins().select(gt, pos, s1)
}

fn emit_3way_branch(
    lctx: &mut LowerCtx<'_, '_>,
    bb_idx: usize,
    op_pc: i64,
    lhs: Value,
    rhs: Value,
    targets: [JitAddr; 3],
) {
    // Only valid selected branches count as executed before leaving/continuing;
    // indirect/FP branch targets fall back cleanly via Tier 0 without double-counting steps!
    let neg_bb = lctx.builder.create_block();
    let ge_bb = lctx.builder.create_block();
    let zero_bb = lctx.builder.create_block();
    let pos_bb = lctx.builder.create_block();

    let is_lt = lctx.builder.ins().icmp(IntCC::SignedLessThan, lhs, rhs);
    lctx.builder.ins().brif(is_lt, neg_bb, &[], ge_bb, &[]);

    lctx.builder.switch_to_block(ge_bb);
    lctx.builder.seal_block(ge_bb);
    let is_eq = lctx.builder.ins().icmp(IntCC::Equal, lhs, rhs);
    lctx.builder.ins().brif(is_eq, zero_bb, &[], pos_bb, &[]);

    for (bb, target) in [
        (neg_bb, targets[0]),
        (zero_bb, targets[1]),
        (pos_bb, targets[2]),
    ] {
        lctx.builder.switch_to_block(bb);
        lctx.builder.seal_block(bb);
        match target {
            JitAddr::Abs(t) => {
                lctx.emit_step_inc();
                lctx.emit_jump_target(target, bb_idx, op_pc, Some(t));
            }
            _ => {
                // Non-absolute target delegates target address validation & control transfer to Tier 0.
                let pc_v = lctx.iconst64(op_pc);
                lctx.emit_exit(JitExitKind::Fallback, pc_v, true);
            }
        }
    }
}
