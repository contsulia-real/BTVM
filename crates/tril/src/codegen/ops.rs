use std::fmt::Write;

use crate::ast::{BinaryOp, UnaryOp};
use crate::mir::*;

use super::{Emitter, GUARD_TRITS, fp_offset};

impl<'a> Emitter<'a> {
    pub(super) fn emit_vec_stmt(&mut self, func: &MirFunc, stmt: &MirStmt) {
        match stmt {
            MirStmt::VecFillConstInt {
                dst,
                value,
                elem_ty,
                len,
            } => {
                if *len > 0 {
                    let w = self.mir.types.width_trits(*elem_ty);
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    writeln!(self.code, "    FILL.{w} {d}, {value}, {len}").unwrap();
                }
            }
            MirStmt::VecFillConstTrit { dst, value, len } => {
                if *len > 0 {
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    writeln!(self.code, "    FILL.1 {d}, {value}, {len}").unwrap();
                }
            }
            MirStmt::VecFillConstBool { dst, value, len } => {
                if *len > 0 {
                    let v = if *value { 1 } else { -1 };
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    writeln!(self.code, "    FILL.1 {d}, {v}, {len}").unwrap();
                }
            }
            MirStmt::VecRepeatCopy {
                dst,
                elem,
                elem_width_trits,
                len,
            } => {
                if *len == 0 || *elem_width_trits == 0 {
                    return;
                }
                if *len <= 8 {
                    for i in 0..*len {
                        let off = i64::from(i * *elem_width_trits);
                        let d = self.resolve_place_addr(func, *dst, off, 0);
                        let s = self.resolve_place_addr(func, *elem, 0, 1);
                        writeln!(self.code, "    COPY {d}, {s}, {elem_width_trits}").unwrap();
                    }
                } else {
                    let ptr_d = self.scratch_addr(func, 3);
                    let ptr_s = self.scratch_addr(func, 4);
                    let t_loop = self.scratch_loop(func);
                    let t_const = self.scratch_const(func);
                    self.emit_addr_of(func, &ptr_d, *dst);
                    self.emit_addr_of(func, &ptr_s, *elem);
                    writeln!(self.code, "    FILL.27 {t_loop}, {len}, 1").unwrap();
                    let loop_lbl = self.next_label("vrepl_loop");
                    let done_lbl = self.next_label("vrepl_done");
                    writeln!(self.code, "{loop_lbl}:").unwrap();
                    writeln!(
                        self.code,
                        "    COPY [{ptr_d}], [{ptr_s}], {elem_width_trits}"
                    )
                    .unwrap();
                    writeln!(self.code, "    FILL.27 {t_const}, 1, 1").unwrap();
                    writeln!(self.code, "    SUB.27 {t_loop}, {t_loop}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    FILL.27 {t_const}, {elem_width_trits}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {ptr_d}, {ptr_d}, {t_const}, 1").unwrap();
                    writeln!(
                        self.code,
                        "    BRS.27 {t_loop}, {done_lbl}, {done_lbl}, {loop_lbl}"
                    )
                    .unwrap();
                    writeln!(self.code, "{done_lbl}:").unwrap();
                }
            }
            MirStmt::VecUnary {
                dst,
                op,
                src,
                elem_ty,
                len,
            } => {
                if *len == 0 {
                    return;
                }
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let s = self.resolve_place_addr(func, *src, 0, 1);
                let w = self.mir.types.width_trits(*elem_ty);
                match op {
                    UnaryOp::Neg => {
                        let m = if elem_ty.is_float() { "FNEG" } else { "NEG" };
                        writeln!(self.code, "    {m}.{w} {d}, {s}, {len}").unwrap();
                    }
                    UnaryOp::NotTrit => {
                        writeln!(self.code, "    NOT {d}, {s}, {len}").unwrap();
                    }
                    UnaryOp::NotBool => unreachable!("bool vectors do not have `!`"),
                    UnaryOp::Deref => unreachable!("deref lowered via IndirectLocal"),
                }
            }
            MirStmt::VecBinary {
                dst,
                op,
                lhs,
                rhs,
                elem_ty,
                len,
            } => {
                if *len == 0 {
                    return;
                }
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let l = self.resolve_place_addr(func, *lhs, 0, 1);
                let r = self.resolve_place_addr(func, *rhs, 0, 2);
                let w = self.mir.types.width_trits(*elem_ty);
                let is_f = elem_ty.is_float();
                match op {
                    BinaryOp::Add => {
                        let m = if is_f { "FADD" } else { "ADD" };
                        writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, {len}").unwrap();
                    }
                    BinaryOp::Sub => {
                        let m = if is_f { "FSUB" } else { "SUB" };
                        writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, {len}").unwrap();
                    }
                    BinaryOp::Mul => {
                        let m = if is_f { "FMUL" } else { "MUL" };
                        writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, {len}").unwrap();
                    }
                    BinaryOp::Div => {
                        let m = if is_f { "FDIV" } else { "DIV" };
                        writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, {len}").unwrap();
                    }
                    BinaryOp::Mod => {
                        writeln!(self.code, "    REM.{w} {d}, {l}, {r}, {len}").unwrap();
                    }
                    BinaryOp::TritAnd => {
                        writeln!(self.code, "    AND {d}, {l}, {r}, {len}").unwrap()
                    }
                    BinaryOp::TritXor => {
                        writeln!(self.code, "    XOR {d}, {l}, {r}, {len}").unwrap()
                    }
                    BinaryOp::TritOr => writeln!(self.code, "    OR {d}, {l}, {r}, {len}").unwrap(),
                    _ => unreachable!("unsupported vector binary op"),
                }
            }
            MirStmt::VecSum {
                dst,
                src,
                elem_ty,
                len,
            } => {
                let w = self.mir.types.width_trits(*elem_ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                if *len == 0 {
                    writeln!(self.code, "    FILL.{w} {d}, 0, 1").unwrap();
                } else {
                    let s = self.resolve_place_addr(func, *src, 0, 1);
                    writeln!(self.code, "    SUM.{w} {d}, {s}, {len}").unwrap();
                }
            }
            MirStmt::ListSum {
                dst,
                data_addr,
                len,
                elem_ty,
            } => {
                let w = self.mir.types.width_trits(*elem_ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let a = self.resolve_place_addr(func, *data_addr, 0, 1);
                let n = self.resolve_place_addr(func, *len, 0, 2);
                let empty_lbl = self.next_label("lsum_empty");
                let non_empty_lbl = self.next_label("lsum_go");
                let done_lbl = self.next_label("lsum_done");
                writeln!(
                    self.code,
                    "    BRS.27 {n}, {empty_lbl}, {empty_lbl}, {non_empty_lbl}"
                )
                .unwrap();
                writeln!(self.code, "{empty_lbl}:").unwrap();
                writeln!(self.code, "    FILL.{w} {d}, 0, 1").unwrap();
                writeln!(self.code, "    JMP {done_lbl}").unwrap();
                writeln!(self.code, "{non_empty_lbl}:").unwrap();
                let ptr_slot = self.scratch_w27(func);
                writeln!(self.code, "    COPY {ptr_slot}, {a}, 27").unwrap();
                writeln!(self.code, "    SUM.{w} {d}, [{ptr_slot}], {n}").unwrap();
                writeln!(self.code, "{done_lbl}:").unwrap();
            }
            MirStmt::VecDot {
                dst,
                lhs,
                rhs,
                elem_ty,
                len,
            } => {
                let w = self.mir.types.width_trits(*elem_ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                if *len == 0 {
                    writeln!(self.code, "    FILL.{w} {d}, 0, 1").unwrap();
                } else {
                    let l = self.resolve_place_addr(func, *lhs, 0, 1);
                    let r = self.resolve_place_addr(func, *rhs, 0, 2);
                    writeln!(self.code, "    DOT.{w} {d}, {l}, {r}, {len}").unwrap();
                }
            }
            MirStmt::VecTDot {
                dst,
                int_vec,
                trit_vec,
                elem_ty,
                len,
            } => {
                let w = self.mir.types.width_trits(*elem_ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                if *len == 0 {
                    writeln!(self.code, "    FILL.{w} {d}, 0, 1").unwrap();
                } else {
                    let a = self.resolve_place_addr(func, *int_vec, 0, 1);
                    let b = self.resolve_place_addr(func, *trit_vec, 0, 2);
                    writeln!(self.code, "    TDOT.{w} {d}, {a}, {b}, {len}").unwrap();
                }
            }
            MirStmt::VecSelect3 {
                dst,
                mask,
                neg,
                zero,
                pos,
                elem_ty,
                len,
            } => {
                let ew = self.mir.types.width_trits(*elem_ty);
                if *len == 0 || ew == 0 {
                    return;
                }
                if matches!(ew, 1 | 3 | 9 | 27) {
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    let c = self.resolve_place_addr(func, *mask, 0, 1);
                    let n = self.resolve_place_addr(func, *neg, 0, 2);
                    let z = self.resolve_place_addr(func, *zero, 0, 3);
                    let p = self.resolve_place_addr(func, *pos, 0, 4);
                    writeln!(self.code, "    SEL3.{ew} {d}, {c}, {n}, {z}, {p}, {len}").unwrap();
                } else {
                    let pd = self.scratch_addr(func, 0);
                    let pm = self.scratch_addr(func, 1);
                    let pn = self.scratch_addr(func, 2);
                    let pz = self.scratch_addr(func, 3);
                    let pp = self.scratch_addr(func, 4);
                    let t_loop = self.scratch_loop(func);
                    let t_const = self.scratch_const(func);
                    self.emit_addr_of(func, &pd, *dst);
                    self.emit_addr_of(func, &pm, *mask);
                    self.emit_addr_of(func, &pn, *neg);
                    self.emit_addr_of(func, &pz, *zero);
                    self.emit_addr_of(func, &pp, *pos);
                    writeln!(self.code, "    FILL.27 {t_loop}, {len}, 1").unwrap();
                    let loop_lbl = self.next_label("sel_loop");
                    let neg_lbl = self.next_label("sel_neg");
                    let zero_lbl = self.next_label("sel_zero");
                    let pos_lbl = self.next_label("sel_pos");
                    let step_lbl = self.next_label("sel_step");
                    let done_lbl = self.next_label("sel_done");
                    writeln!(self.code, "{loop_lbl}:").unwrap();
                    writeln!(
                        self.code,
                        "    BR3 [{pm}], {neg_lbl}, {zero_lbl}, {pos_lbl}"
                    )
                    .unwrap();
                    writeln!(self.code, "{neg_lbl}:").unwrap();
                    writeln!(self.code, "    COPY [{pd}], [{pn}], {ew}").unwrap();
                    writeln!(self.code, "    JMP {step_lbl}").unwrap();
                    writeln!(self.code, "{zero_lbl}:").unwrap();
                    writeln!(self.code, "    COPY [{pd}], [{pz}], {ew}").unwrap();
                    writeln!(self.code, "    JMP {step_lbl}").unwrap();
                    writeln!(self.code, "{pos_lbl}:").unwrap();
                    writeln!(self.code, "    COPY [{pd}], [{pp}], {ew}").unwrap();
                    writeln!(self.code, "{step_lbl}:").unwrap();
                    writeln!(self.code, "    FILL.27 {t_const}, 1, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {pm}, {pm}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    SUB.27 {t_loop}, {t_loop}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    FILL.27 {t_const}, {ew}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {pd}, {pd}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {pn}, {pn}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {pz}, {pz}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {pp}, {pp}, {t_const}, 1").unwrap();
                    writeln!(
                        self.code,
                        "    BRS.27 {t_loop}, {done_lbl}, {done_lbl}, {loop_lbl}"
                    )
                    .unwrap();
                    writeln!(self.code, "{done_lbl}:").unwrap();
                }
            }
            _ => unreachable!("non-vector stmt passed to emit_vec_stmt"),
        }
    }

    pub(super) fn emit_call_stmt(
        &mut self,
        func: &MirFunc,
        frame_locals: i64,
        probed_to: i64,
        stmt: &MirStmt,
    ) {
        match stmt {
            MirStmt::VtableAddr { dst, vtable_id } => {
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let label = &self.mir.vtables[vtable_id.0].label;
                writeln!(self.code, "    FILL.27 {d}, {label}, 1").unwrap();
            }
            MirStmt::FuncAddr {
                dst,
                func: target_fn,
            } => {
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let label = self.func_label(*target_fn);
                writeln!(self.code, "    FILL.27 {d}, {label}, 1").unwrap();
            }
            MirStmt::ClosureCall {
                dst,
                callee,
                func_ty,
                args,
            } => {
                let layout = compute_func_call_layout(&self.mir.types, *func_ty);
                let child_fp_neg = frame_locals + layout.total_io_size;
                let first_probe = probed_to + GUARD_TRITS;
                if child_fp_neg >= first_probe {
                    self.emit_stack_probe_range(first_probe, child_fp_neg);
                }
                writeln!(self.code, "    GETFP {}", fp_offset(-(child_fp_neg - 27))).unwrap();
                if layout.has_sret {
                    let sret_dst = dst.expect("composite closure call requires sret destination");
                    let slot_addr = fp_offset(-(child_fp_neg - 54));
                    self.emit_addr_of(func, &slot_addr, sret_dst);
                }
                let fn_ptr = self.resolve_place_addr(func, *callee, 27, 0);
                let target_slot = fp_offset(-(child_fp_neg - layout.target_offset));
                writeln!(self.code, "    COPY {target_slot}, {fn_ptr}, 27").unwrap();

                let env_ptr = self.resolve_place_addr(func, *callee, 0, 0);
                let env_slot = fp_offset(-(child_fp_neg - layout.self_fp_offset));
                writeln!(self.code, "    COPY {env_slot}, {env_ptr}, 27").unwrap();

                for (arg, param) in args.iter().zip(&layout.params) {
                    let d_slot = fp_offset(-(child_fp_neg - param.fp_offset));
                    match arg {
                        CallArg::ByValue(arg_place) => {
                            let w = self.mir.types.width_trits(param.ty);
                            if w > 0 {
                                let s = self.resolve_place_addr(func, *arg_place, 0, 0);
                                writeln!(self.code, "    COPY {d_slot}, {s}, {w}").unwrap();
                            }
                        }
                        CallArg::ByAddr(arg_place) => {
                            self.emit_addr_of(func, &d_slot, *arg_place);
                        }
                    }
                }
                writeln!(self.code, "    SETFP {}", fp_offset(-child_fp_neg)).unwrap();
                writeln!(
                    self.code,
                    "    JAL [FP+0], {}",
                    fp_offset(layout.target_offset)
                )
                .unwrap();
                writeln!(self.code, "    SETFP [[FP+27]]").unwrap();
                if !layout.has_sret
                    && let Some(d_place) = dst
                {
                    let w = self.mir.types.width_trits(layout.return_type);
                    if w > 0 {
                        let d = self.resolve_place_addr(func, *d_place, 0, 0);
                        let s = fp_offset(-(child_fp_neg - 54));
                        writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                    }
                }
            }
            MirStmt::IfaceCall {
                dst,
                receiver,
                iface_id,
                method_idx,
                args,
            } => {
                let layout = compute_iface_call_layout(&self.mir.types, *iface_id, *method_idx);
                let child_fp_neg = frame_locals + layout.total_io_size;
                let first_probe = probed_to + GUARD_TRITS;
                if child_fp_neg >= first_probe {
                    self.emit_stack_probe_range(first_probe, child_fp_neg);
                }
                writeln!(self.code, "    GETFP {}", fp_offset(-(child_fp_neg - 27))).unwrap();
                if layout.has_sret {
                    let sret_dst = dst.expect("composite iface call requires sret destination");
                    let slot_addr = fp_offset(-(child_fp_neg - 54));
                    self.emit_addr_of(func, &slot_addr, sret_dst);
                }
                let vt_ptr = self.resolve_place_addr(func, *receiver, 27, 0);
                let t_w27 = self.scratch_w27(func);
                writeln!(self.code, "    COPY {t_w27}, {vt_ptr}, 27").unwrap();
                if *method_idx > 0 {
                    let t_const = self.scratch_const(func);
                    writeln!(
                        self.code,
                        "    FILL.27 {t_const}, {}, 1",
                        (*method_idx as i64) * 27
                    )
                    .unwrap();
                    writeln!(self.code, "    ADD.27 {t_w27}, {t_w27}, {t_const}, 1").unwrap();
                }
                let target_slot = fp_offset(-(child_fp_neg - layout.target_offset));
                writeln!(self.code, "    COPY {target_slot}, [{t_w27}], 27").unwrap();

                let data_ptr = self.resolve_place_addr(func, *receiver, 0, 0);
                let self_slot = fp_offset(-(child_fp_neg - layout.self_fp_offset));
                writeln!(self.code, "    COPY {self_slot}, {data_ptr}, 27").unwrap();

                for (arg, param) in args.iter().zip(&layout.params) {
                    let d_slot = fp_offset(-(child_fp_neg - param.fp_offset));
                    match arg {
                        CallArg::ByValue(arg_place) => {
                            let w = self.mir.types.width_trits(param.ty);
                            if w > 0 {
                                let s = self.resolve_place_addr(func, *arg_place, 0, 0);
                                writeln!(self.code, "    COPY {d_slot}, {s}, {w}").unwrap();
                            }
                        }
                        CallArg::ByAddr(arg_place) => {
                            self.emit_addr_of(func, &d_slot, *arg_place);
                        }
                    }
                }
                writeln!(self.code, "    SETFP {}", fp_offset(-child_fp_neg)).unwrap();
                writeln!(
                    self.code,
                    "    JAL [FP+0], {}",
                    fp_offset(layout.target_offset)
                )
                .unwrap();
                writeln!(self.code, "    SETFP [[FP+27]]").unwrap();
                if !layout.has_sret
                    && let Some(d_place) = dst
                {
                    let w = self.mir.types.width_trits(layout.return_type);
                    if w > 0 {
                        let d = self.resolve_place_addr(func, *d_place, 0, 0);
                        let s = fp_offset(-(child_fp_neg - 54));
                        writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                    }
                }
            }
            MirStmt::Call {
                dst,
                func: callee_id,
                args,
            } => {
                let callee = &self.mir.funcs[callee_id.0];
                let child_fp_neg = frame_locals + callee.io_size;
                // 0. Guard-aware continuous stack probe across frame_locals + child interface (§7).
                let first_probe = probed_to + GUARD_TRITS;
                if child_fp_neg >= first_probe {
                    self.emit_stack_probe_range(first_probe, child_fp_neg);
                }
                // 1. Store caller's FP into callee's `[child_FP + 27]` slot.
                writeln!(self.code, "    GETFP {}", fp_offset(-(child_fp_neg - 27))).unwrap();
                // 2. Write hidden `sret` destination address into `[child_FP + 54]` if composite return.
                if callee.has_sret {
                    let sret_dst = dst.expect("composite call requires sret destination");
                    let slot_addr = fp_offset(-(child_fp_neg - 54));
                    self.emit_addr_of(func, &slot_addr, sret_dst);
                }
                // 3. Populate explicit arguments (scalars by value, composites/`var` by 27T address).
                for (arg, param) in args.iter().zip(&callee.params) {
                    let d_slot = fp_offset(-(child_fp_neg - param.fp_offset));
                    match arg {
                        CallArg::ByValue(arg_place) => {
                            let w = self.mir.types.width_trits(param.ty);
                            if w > 0 {
                                let s = self.resolve_place_addr(func, *arg_place, 0, 0);
                                writeln!(self.code, "    COPY {d_slot}, {s}, {w}").unwrap();
                            }
                        }
                        CallArg::ByAddr(arg_place) => {
                            self.emit_addr_of(func, &d_slot, *arg_place);
                        }
                    }
                }
                // 4. Switch FP to child frame, JAL, then restore caller FP from `[[FP+27]]`.
                writeln!(self.code, "    SETFP {}", fp_offset(-child_fp_neg)).unwrap();
                writeln!(self.code, "    JAL [FP+0], {}", self.func_label(callee.id)).unwrap();
                writeln!(self.code, "    SETFP [[FP+27]]").unwrap();
                // 5. Copy native scalar return value from `[child_FP + 54]` to destination if needed.
                if !callee.has_sret
                    && let Some(d_place) = dst
                {
                    let w = self.mir.types.width_trits(callee.return_type);
                    if w > 0 {
                        let d = self.resolve_place_addr(func, *d_place, 0, 0);
                        let s = fp_offset(-(child_fp_neg - 54));
                        writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                    }
                }
            }
            _ => unreachable!("non-call stmt passed to emit_call_stmt"),
        }
    }

    pub(super) fn emit_binary(
        &mut self,
        func: &MirFunc,
        dst: Place,
        op: BinaryOp,
        lhs: Place,
        rhs: Place,
    ) {
        let d = self.resolve_place_addr(func, dst, 0, 0);
        let l = self.resolve_place_addr(func, lhs, 0, 1);
        let r = self.resolve_place_addr(func, rhs, 0, 2);
        let ty = lhs.ty;
        let w = self.mir.types.width_trits(ty);

        match op {
            BinaryOp::Add => {
                let m = if ty.is_float() { "FADD" } else { "ADD" };
                writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::Sub => {
                let m = if ty.is_float() { "FSUB" } else { "SUB" };
                writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::Mul => {
                let m = if ty.is_float() { "FMUL" } else { "MUL" };
                writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::Div => {
                let m = if ty.is_float() { "FDIV" } else { "DIV" };
                writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::Mod => {
                writeln!(self.code, "    REM.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::TritAnd => writeln!(self.code, "    AND {d}, {l}, {r}, 1").unwrap(),
            BinaryOp::TritXor => writeln!(self.code, "    XOR {d}, {l}, {r}, 1").unwrap(),
            BinaryOp::TritOr => writeln!(self.code, "    OR {d}, {l}, {r}, 1").unwrap(),
            BinaryOp::Eq if !ty.is_float() => {
                writeln!(self.code, "    EQ.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::Ne if !ty.is_float() => {
                writeln!(self.code, "    EQ.{w} {d}, {l}, {r}, 1").unwrap();
                writeln!(self.code, "    NOT {d}, {d}, 1").unwrap();
            }
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge if !ty.is_float() => {
                let t_rel = self.scratch_rel(func);
                writeln!(self.code, "    CMP.{w} {t_rel}, {l}, {r}, 1").unwrap();
                let (v_lt, v_eq, v_gt) = match op {
                    BinaryOp::Lt => (1, -1, -1),
                    BinaryOp::Le => (1, 1, -1),
                    BinaryOp::Gt => (-1, -1, 1),
                    BinaryOp::Ge => (-1, 1, 1),
                    _ => unreachable!(),
                };
                self.emit_3way_bool_assign(&t_rel, &d, v_lt, v_eq, v_gt);
            }
            BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::Eq
            | BinaryOp::Ne => {
                let t_rel = self.scratch_rel(func);
                let t_ord = self.scratch_ord(func);
                writeln!(self.code, "    FCMP.{w} {t_rel}, {t_ord}, {l}, {r}, 1").unwrap();
                let unord_lbl = self.next_label("fcmp_unord");
                let ord_lbl = self.next_label("fcmp_ord");
                let done_lbl = self.next_label("fcmp_done");
                writeln!(
                    self.code,
                    "    BR3 {t_ord}, {unord_lbl}, {unord_lbl}, {ord_lbl}"
                )
                .unwrap();
                writeln!(self.code, "{unord_lbl}:").unwrap();
                let v_unord = if op == BinaryOp::Ne { 1 } else { -1 };
                writeln!(self.code, "    FILL.1 {d}, {v_unord}, 1").unwrap();
                writeln!(self.code, "    JMP {done_lbl}").unwrap();
                writeln!(self.code, "{ord_lbl}:").unwrap();
                let (v_lt, v_eq, v_gt) = match op {
                    BinaryOp::Lt => (1, -1, -1),
                    BinaryOp::Le => (1, 1, -1),
                    BinaryOp::Gt => (-1, -1, 1),
                    BinaryOp::Ge => (-1, 1, 1),
                    BinaryOp::Eq => (-1, 1, -1),
                    BinaryOp::Ne => (1, -1, 1),
                    _ => unreachable!(),
                };
                self.emit_3way_bool_assign(&t_rel, &d, v_lt, v_eq, v_gt);
                writeln!(self.code, "{done_lbl}:").unwrap();
            }
            BinaryOp::BoolAnd | BinaryOp::BoolOr => {
                unreachable!("lowered to short-circuit branches in MIR")
            }
        }
    }

    fn emit_3way_bool_assign(&mut self, sel: &str, dst: &str, v_lt: i8, v_eq: i8, v_gt: i8) {
        let lt_lbl = self.next_label("cmp_lt");
        let eq_lbl = self.next_label("cmp_eq");
        let gt_lbl = self.next_label("cmp_gt");
        let done_lbl = self.next_label("cmp_done");
        writeln!(self.code, "    BR3 {sel}, {lt_lbl}, {eq_lbl}, {gt_lbl}").unwrap();
        writeln!(self.code, "{lt_lbl}:").unwrap();
        writeln!(self.code, "    FILL.1 {dst}, {v_lt}, 1").unwrap();
        writeln!(self.code, "    JMP {done_lbl}").unwrap();
        writeln!(self.code, "{eq_lbl}:").unwrap();
        writeln!(self.code, "    FILL.1 {dst}, {v_eq}, 1").unwrap();
        writeln!(self.code, "    JMP {done_lbl}").unwrap();
        writeln!(self.code, "{gt_lbl}:").unwrap();
        writeln!(self.code, "    FILL.1 {dst}, {v_gt}, 1").unwrap();
        writeln!(self.code, "{done_lbl}:").unwrap();
    }

    pub(super) fn emit_term(&mut self, func: &MirFunc, term: &MirTerm, next_bb: Option<BlockId>) {
        match term {
            MirTerm::Goto(bb) => {
                if next_bb != Some(*bb) {
                    writeln!(self.code, "    JMP __fn_{}_bb{}", func.symbol, bb.0).unwrap();
                }
            }
            MirTerm::BranchBool {
                cond,
                true_bb,
                false_bb,
            } => {
                let c = self.resolve_place_addr(func, *cond, 0, 0);
                let f_lbl = format!("__fn_{}_bb{}", func.symbol, false_bb.0);
                let t_lbl = format!("__fn_{}_bb{}", func.symbol, true_bb.0);
                writeln!(self.code, "    BR3 {c}, {f_lbl}, {f_lbl}, {t_lbl}").unwrap();
            }
            MirTerm::BranchTrit {
                scrutinee,
                neg_bb,
                zero_bb,
                pos_bb,
            } => {
                let s = self.resolve_place_addr(func, *scrutinee, 0, 0);
                writeln!(
                    self.code,
                    "    BR3 {s}, __fn_{}_bb{}, __fn_{}_bb{}, __fn_{}_bb{}",
                    func.symbol, neg_bb.0, func.symbol, zero_bb.0, func.symbol, pos_bb.0
                )
                .unwrap();
            }
            MirTerm::BranchCmp {
                lhs,
                rhs,
                lt_bb,
                eq_bb,
                gt_bb,
            } => {
                let l = self.resolve_place_addr(func, *lhs, 0, 0);
                let r = self.resolve_place_addr(func, *rhs, 0, 1);
                let w = self.mir.types.width_trits(lhs.ty);
                writeln!(
                    self.code,
                    "    BRCMP.{w} {l}, {r}, __fn_{}_bb{}, __fn_{}_bb{}, __fn_{}_bb{}",
                    func.symbol, lt_bb.0, func.symbol, eq_bb.0, func.symbol, gt_bb.0
                )
                .unwrap();
            }
            MirTerm::BranchSign {
                src,
                lt_bb,
                eq_bb,
                gt_bb,
            } => {
                let s = self.resolve_place_addr(func, *src, 0, 0);
                let w = self.mir.types.width_trits(src.ty);
                writeln!(
                    self.code,
                    "    BRS.{w} {s}, __fn_{}_bb{}, __fn_{}_bb{}, __fn_{}_bb{}",
                    func.symbol, lt_bb.0, func.symbol, eq_bb.0, func.symbol, gt_bb.0
                )
                .unwrap();
            }
            MirTerm::Return => {
                writeln!(self.code, "    JMP [FP+0]").unwrap();
            }
        }
    }
}
