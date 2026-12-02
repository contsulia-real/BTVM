//! Submodule extracted from parent module.

use super::*;

fn typed_stmt_line(stmt: &TypedStmt) -> u32 {
    let line = match stmt {
        TypedStmt::Assign { value, .. }
        | TypedStmt::CompoundAssign { value, .. }
        | TypedStmt::Expr(value)
        | TypedStmt::Return { value: Some(value) } => value.span.line,
        TypedStmt::If { cond, .. } | TypedStmt::While { cond, .. } => cond.span.line,
        TypedStmt::For { iter, .. } => iter.span.line,
        TypedStmt::Match { scrutinee, .. } => scrutinee.span.line,
        TypedStmt::Unsafe(_)
        | TypedStmt::Asm { .. }
        | TypedStmt::Loop { .. }
        | TypedStmt::Break
        | TypedStmt::Continue
        | TypedStmt::Return { value: None } => 0,
    };
    u32::try_from(line).unwrap_or(0)
}

impl<'a> LowerCtx<'a> {
    pub(super) fn lower_block(&mut self, block: &TypedBlock) {
        self.push_lexical_scope(&block.owned_locals);
        for stmt in &block.stmts {
            if self.terminated {
                break;
            }
            self.lower_stmt(stmt);
        }
        self.pop_and_drop_cleanup_frame();
    }

    pub(super) fn lower_stmt(&mut self, stmt: &TypedStmt) {
        let line = typed_stmt_line(stmt);
        if line > 0 && line != self.last_source_line {
            self.last_source_line = line;
            self.emit(MirStmt::SourceLine(line));
        }
        match stmt {
            TypedStmt::Unsafe(block) => {
                self.lower_block(block);
            }
            TypedStmt::Asm { parts } => {
                let mut mir_parts = Vec::with_capacity(parts.len());
                let mut touched_places = Vec::new();
                for part in parts {
                    match part {
                        TypedAsmPart::Raw(s) => mir_parts.push(MirAsmPart::Raw(s.clone())),
                        TypedAsmPart::Slot {
                            root,
                            is_global,
                            field_offset,
                            double_deref,
                            extra_trit_offset,
                        } => {
                            let base_p = self.var_place(*root, *is_global, Type::I27);
                            touched_places.push(base_p);
                            if let PlaceRoot::Local(lid) = base_p.root {
                                if self.temp_locals.contains(&lid) {
                                    self.addr_taken_temps.insert(lid);
                                }
                            }
                            let total_off = *field_offset + *extra_trit_offset;
                            if let PlaceRoot::IndirectParam(_) = base_p.root {
                                if total_off == 0 {
                                    mir_parts.push(MirAsmPart::PlaceAddr(base_p));
                                } else {
                                    // §6.4: Pre-compute indirect parameter field address into private `__asm_addr_k`
                                    let tmp = self.new_temp(Type::I27);
                                    if let PlaceRoot::Local(lid) = tmp.root {
                                        self.addr_taken_temps.insert(lid);
                                    }
                                    self.emit(MirStmt::AddrOf {
                                        dst: tmp,
                                        src: base_p.project(total_off, Type::I27),
                                    });
                                    touched_places.push(tmp);
                                    mir_parts.push(MirAsmPart::IndirectPtrPlace(tmp));
                                }
                            } else if *double_deref {
                                mir_parts.push(MirAsmPart::IndirectPtrPlace(
                                    base_p.project(total_off, Type::I27),
                                ));
                            } else {
                                mir_parts.push(MirAsmPart::PlaceAddr(
                                    base_p.project(total_off, Type::I27),
                                ));
                            }
                        }
                    }
                }
                self.emit(MirStmt::AsmBlock {
                    parts: mir_parts,
                    touched_places,
                });
            }
            TypedStmt::Assign { target, value } => match &target.root {
                TypedPlaceRoot::Var {
                    id,
                    is_global: false,
                } if target.steps.is_empty() && self.drop_flags.contains_key(id) => {
                    let tmp = self.lower_owned_replacement(value);
                    if !self.terminated {
                        self.emit_drop_var_if_live(*id);
                        let dst = self.var_place(*id, false, target.ty);
                        self.emit(MirStmt::Copy { dst, src: tmp });
                        self.emit(MirStmt::ConstBool {
                            dst: self.drop_flags[id],
                            value: true,
                        });
                    }
                }
                _ if self.types.needs_drop(target.ty) => {
                    self.push_temp_scope();
                    let dst = self.lower_typed_place(target);
                    if !self.terminated {
                        let tmp = self.lower_owned_replacement(value);
                        if !self.terminated {
                            self.emit_drop_place(dst, target.ty);
                            self.emit(MirStmt::Copy { dst, src: tmp });
                        }
                    }
                    self.pop_and_drop_cleanup_frame();
                }
                _ => {
                    self.push_temp_scope();
                    let dst = self.lower_typed_place(target);
                    if !self.terminated {
                        let res = self.lower_expr(value, Some(dst));
                        if !self.terminated && res != dst && self.types.width_trits(dst.ty) > 0 {
                            self.emit(MirStmt::Copy { dst, src: res });
                        }
                    }
                    self.pop_and_drop_cleanup_frame();
                }
            },
            TypedStmt::CompoundAssign { target, op, value } => {
                self.push_temp_scope();
                let dst = self.lower_typed_place(target);
                if self.terminated {
                    self.pop_and_drop_cleanup_frame();
                    return;
                }
                let lhs = if self.expr_may_mutate_place(value, dst) {
                    let pinned = self.new_temp(dst.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: dst,
                    });
                    pinned
                } else {
                    dst
                };
                let rhs = self.lower_expr(value, None);
                if self.terminated {
                    self.pop_and_drop_cleanup_frame();
                    return;
                }
                if let Type::Vec(vid) = dst.ty {
                    let vdef = self.types.vec_def(vid);
                    if vdef.len > 0 {
                        let out = if self.can_write_vec_op_directly(dst, &[lhs, rhs]) {
                            dst
                        } else {
                            self.new_temp(dst.ty)
                        };
                        self.emit(MirStmt::VecBinary {
                            dst: out,
                            op: *op,
                            lhs,
                            rhs,
                            elem_ty: vdef.elem,
                            len: vdef.len,
                        });
                        if out != dst {
                            self.emit(MirStmt::Copy { dst, src: out });
                        }
                    }
                } else {
                    self.emit(MirStmt::Binary {
                        dst,
                        op: *op,
                        lhs,
                        rhs,
                    });
                }
                self.pop_and_drop_cleanup_frame();
            }
            TypedStmt::If {
                cond,
                then_block,
                else_block,
            } => {
                self.push_temp_scope();
                let c_raw = self.lower_expr(cond, None);
                let c = self.pin_cond_before_temp_drop(c_raw);
                self.pop_and_drop_cleanup_frame();
                if self.terminated {
                    return;
                }

                let then_bb = self.new_block();
                let else_bb = self.new_block();
                let join_bb = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond: c,
                    true_bb: then_bb,
                    false_bb: if else_block.is_some() {
                        else_bb
                    } else {
                        join_bb
                    },
                });

                self.switch_to(then_bb);
                self.lower_block(then_block);
                let then_falls = !self.terminated;
                if then_falls {
                    self.set_term(MirTerm::Goto(join_bb));
                }

                let mut else_falls = else_block.is_none();
                if let Some(eb) = else_block {
                    self.switch_to(else_bb);
                    self.lower_block(eb);
                    if !self.terminated {
                        else_falls = true;
                        self.set_term(MirTerm::Goto(join_bb));
                    }
                }

                if then_falls || else_falls {
                    self.switch_to(join_bb);
                } else {
                    self.terminated = true;
                }
            }
            TypedStmt::While { cond, body } => {
                let cond_bb = self.new_block();
                let body_bb = self.new_block();
                let exit_bb = self.new_block();
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(cond_bb);
                self.push_temp_scope();
                let c_raw = self.lower_expr(cond, None);
                let c = self.pin_cond_before_temp_drop(c_raw);
                self.pop_and_drop_cleanup_frame();
                if self.terminated {
                    return;
                }
                self.set_term(MirTerm::BranchBool {
                    cond: c,
                    true_bb: body_bb,
                    false_bb: exit_bb,
                });

                let loop_depth = self.cleanup_stack.len();
                self.loop_stack.push((cond_bb, exit_bb, loop_depth));
                self.switch_to(body_bb);
                self.lower_block(body);
                if !self.terminated {
                    self.set_term(MirTerm::Goto(cond_bb));
                }
                self.loop_stack.pop();

                self.switch_to(exit_bb);
            }
            TypedStmt::Loop { body } => {
                let body_bb = self.new_block();
                let exit_bb = self.new_block();
                self.set_term(MirTerm::Goto(body_bb));

                let loop_depth = self.cleanup_stack.len();
                self.loop_stack.push((body_bb, exit_bb, loop_depth));
                self.switch_to(body_bb);
                self.lower_block(body);
                if !self.terminated {
                    self.set_term(MirTerm::Goto(body_bb));
                }
                self.loop_stack.pop();

                self.switch_to(exit_bb);
            }
            TypedStmt::For {
                var_id, iter, body, ..
            } => {
                self.push_temp_scope();
                let iter_p = self.lower_expr(iter, None);
                if self.terminated {
                    self.pop_and_drop_cleanup_frame();
                    return;
                }
                if let PlaceRoot::Local(lid) = iter_p.root {
                    if self.temp_locals.contains(&lid) {
                        self.addr_taken_temps.insert(lid);
                    }
                }
                let one = self.word(1);
                let idx_p = self.word(0);
                let (len_p, stride) = match iter.ty {
                    Type::Vec(vid) => {
                        let def = self.types.vec_def(vid);
                        (self.word(i64::from(def.len)), def.elem_width_trits)
                    }
                    Type::List(lid) => (
                        iter_p.project(27, Type::I27),
                        self.types.lists[lid.0].elem_width_trits,
                    ),
                    Type::Slice(sid) => (
                        iter_p.project(27, Type::I27),
                        self.types.slice_def(sid).elem_width_trits,
                    ),
                    _ => unreachable!("checked for iterator"),
                };
                let ptr_lid = self.borrowed_ptr_locals[var_id];
                let ptr_place = Place::local(ptr_lid, Type::I27);

                let cond_bb = self.new_block();
                let body_bb = self.new_block();
                let step_bb = self.new_block();
                let exit_bb = self.new_block();
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(cond_bb);
                let cond_p = self.binary(BinaryOp::Lt, idx_p, len_p, Type::Bool);
                self.set_term(MirTerm::BranchBool {
                    cond: cond_p,
                    true_bb: body_bb,
                    false_bb: exit_bb,
                });

                self.switch_to(body_bb);
                if matches!(iter.ty, Type::Vec(_)) {
                    self.emit(MirStmt::IndexAddr {
                        dst_ptr: ptr_place,
                        base: iter_p,
                        index: idx_p,
                        stride_trits: stride,
                    });
                } else {
                    self.emit(MirStmt::DynamicIndexAddr {
                        dst_ptr: ptr_place,
                        data_addr: iter_p.project(0, Type::I27),
                        index: idx_p,
                        stride_trits: stride,
                    });
                }
                let loop_depth = self.cleanup_stack.len();
                self.loop_stack.push((step_bb, exit_bb, loop_depth));
                self.lower_block(body);
                if !self.terminated {
                    self.set_term(MirTerm::Goto(step_bb));
                }
                self.loop_stack.pop();

                self.switch_to(step_bb);
                self.emit(MirStmt::Binary {
                    dst: idx_p,
                    op: BinaryOp::Add,
                    lhs: idx_p,
                    rhs: one,
                });
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(exit_bb);
                self.pop_and_drop_cleanup_frame();
            }
            TypedStmt::Break => {
                let &(_, break_bb, depth) = self.loop_stack.last().expect("checked loop");
                self.unwind_cleanups_from(depth);
                self.set_term(MirTerm::Goto(break_bb));
            }
            TypedStmt::Continue => {
                let &(cont_bb, _, depth) = self.loop_stack.last().expect("checked loop");
                self.unwind_cleanups_from(depth);
                self.set_term(MirTerm::Goto(cont_bb));
            }
            TypedStmt::Return { value } => {
                self.push_temp_scope();
                if let Some(expr) = value {
                    let dst = if self.func_ret_ty.is_composite() {
                        Place::sret_ptr(self.func_ret_ty)
                    } else {
                        Place::return_slot(expr.ty)
                    };
                    let res = self.lower_expr(expr, Some(dst));
                    if !self.terminated && res != dst && self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst, src: res });
                    }
                }
                self.pop_and_drop_cleanup_frame();
                if !self.terminated {
                    self.unwind_cleanups_from(0);
                    self.set_term(MirTerm::Return);
                }
            }
            TypedStmt::Match {
                scrutinee,
                consumes_scrutinee,
                arms,
            } => {
                self.push_temp_scope();
                self.lower_match(scrutinee, *consumes_scrutinee, arms, None);
                self.pop_and_drop_cleanup_frame();
            }
            TypedStmt::Expr(expr) => {
                self.push_temp_scope();
                self.lower_expr(expr, None);
                self.pop_and_drop_cleanup_frame();
            }
        }
    }

    pub(super) fn lower_owned_replacement(&mut self, value: &TypedExpr) -> Place {
        self.push_temp_scope();
        let tmp = self.new_temp(value.ty);
        let res = self.lower_expr(value, Some(tmp));
        if !self.terminated && res != tmp {
            self.emit(MirStmt::Copy { dst: tmp, src: res });
        }
        self.pop_and_drop_cleanup_frame();
        tmp
    }

    pub(super) fn lower_match_arm_body(&mut self, arm: &TypedMatchArm, expr_dst: Option<Place>) {
        self.push_lexical_scope(&arm.body.owned_locals);
        for stmt in &arm.body.stmts {
            if self.terminated {
                break;
            }
            self.lower_stmt(stmt);
        }
        if !self.terminated {
            if let (Some(dst), Some(res_expr)) = (expr_dst, &arm.result) {
                self.push_temp_scope();
                let res = self.lower_expr(res_expr, Some(dst));
                if !self.terminated && res != dst {
                    self.emit(MirStmt::Copy { dst, src: res });
                }
                self.pop_and_drop_cleanup_frame();
            }
        }
        self.pop_and_drop_cleanup_frame();
    }

    pub(super) fn lower_match(
        &mut self,
        scrutinee: &TypedExpr,
        consumes_scrutinee: bool,
        arms: &[TypedMatchArm],
        expr_dst: Option<Place>,
    ) {
        let is_pure_trit = scrutinee.ty == Type::Trit
            && arms
                .iter()
                .all(|a| matches!(a.pattern, TypedPattern::Trit(_) | TypedPattern::Wildcard));

        if is_pure_trit {
            let scr = self.lower_expr(scrutinee, None);
            if self.terminated {
                return;
            }
            let neg_bb = self.new_block();
            let zero_bb = self.new_block();
            let pos_bb = self.new_block();
            let join_bb = self.new_block();

            let pick_arm = |val: i8| -> &TypedMatchArm {
                arms.iter()
                    .find(|a| {
                        matches!(a.pattern, TypedPattern::Trit(v) if v == val)
                            || matches!(a.pattern, TypedPattern::Wildcard)
                    })
                    .expect("exhaustive trit match")
            };

            self.set_term(MirTerm::BranchTrit {
                scrutinee: scr,
                neg_bb,
                zero_bb,
                pos_bb,
            });

            let mut any_falls = false;
            for (bb, arm) in [
                (neg_bb, pick_arm(-1)),
                (zero_bb, pick_arm(0)),
                (pos_bb, pick_arm(1)),
            ] {
                self.switch_to(bb);
                self.push_lexical_scope(&arm.pattern_owned_locals);
                self.lower_match_arm_body(arm, expr_dst);
                self.pop_and_drop_cleanup_frame();
                if !self.terminated {
                    any_falls = true;
                    self.set_term(MirTerm::Goto(join_bb));
                }
            }

            if any_falls {
                self.switch_to(join_bb);
            } else {
                self.terminated = true;
            }
            return;
        }

        // General match: evaluate scrutinee once.
        let mut scr = if consumes_scrutinee && self.types.needs_drop(scrutinee.ty) {
            let scr_slot = self.new_temp(scrutinee.ty);
            let res = self.lower_expr(scrutinee, Some(scr_slot));
            if !self.terminated && res != scr_slot {
                self.emit(MirStmt::Copy {
                    dst: scr_slot,
                    src: res,
                });
            }
            scr_slot
        } else {
            self.lower_expr(scrutinee, None)
        };
        if self.terminated {
            return;
        }
        if !self.is_temp_place(scr)
            && arms
                .iter()
                .any(|a| matches!(a.pattern, TypedPattern::Predicate { .. }))
        {
            let pinned = self.new_temp(scr.ty);
            self.emit(MirStmt::Copy {
                dst: pinned,
                src: scr,
            });
            scr = pinned;
        }

        let arm_bbs: Vec<BlockId> = arms.iter().map(|_| self.new_block()).collect();
        let join_bb = self.new_block();

        for (idx, arm) in arms.iter().enumerate() {
            let is_last = idx + 1 == arms.len();
            let arm_bb = arm_bbs[idx];
            match &arm.pattern {
                TypedPattern::Wildcard => {
                    self.set_term(MirTerm::Goto(arm_bb));
                    break;
                }
                _ if is_last => {
                    self.set_term(MirTerm::Goto(arm_bb));
                }
                TypedPattern::Bool(val) => {
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: scr,
                        true_bb: if *val { arm_bb } else { next_bb },
                        false_bb: if *val { next_bb } else { arm_bb },
                    });
                    self.switch_to(next_bb);
                }
                TypedPattern::Trit(v) => {
                    let lit = self.new_temp(Type::Trit);
                    self.emit(MirStmt::ConstTrit {
                        dst: lit,
                        value: *v,
                    });
                    let cmp = self.new_temp(Type::Bool);
                    self.emit(MirStmt::Binary {
                        dst: cmp,
                        op: BinaryOp::Eq,
                        lhs: scr,
                        rhs: lit,
                    });
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: cmp,
                        true_bb: arm_bb,
                        false_bb: next_bb,
                    });
                    self.switch_to(next_bb);
                }
                TypedPattern::Int(v) => {
                    let lit = self.new_temp(scr.ty);
                    self.emit(MirStmt::ConstInt {
                        dst: lit,
                        value: *v,
                    });
                    let cmp = self.new_temp(Type::Bool);
                    self.emit(MirStmt::Binary {
                        dst: cmp,
                        op: BinaryOp::Eq,
                        lhs: scr,
                        rhs: lit,
                    });
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: cmp,
                        true_bb: arm_bb,
                        false_bb: next_bb,
                    });
                    self.switch_to(next_bb);
                }
                TypedPattern::ConstVar { id, is_global, ty } => {
                    let c_place = self.var_place(*id, *is_global, *ty);
                    let (lhs_p, rhs_p) = match (scr.ty, *ty) {
                        (Type::Enum(eid), _) => {
                            let tag_ty = self.types.enums[eid.0].tag_ty;
                            (scr.project(0, tag_ty), c_place.project(0, tag_ty))
                        }
                        (st, ct) if st == ct => (scr, c_place),
                        (st, ct) => {
                            let common = st.unify_numeric(ct).expect("checked match constant type");
                            let l = self.coerce_temp(scr, common);
                            let r = self.coerce_temp(c_place, common);
                            (l, r)
                        }
                    };
                    let cmp = self.new_temp(Type::Bool);
                    self.emit(MirStmt::Binary {
                        dst: cmp,
                        op: BinaryOp::Eq,
                        lhs: lhs_p,
                        rhs: rhs_p,
                    });
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: cmp,
                        true_bb: arm_bb,
                        false_bb: next_bb,
                    });
                    self.switch_to(next_bb);
                }
                TypedPattern::Predicate { func, widen_to } => {
                    let arg_p = self.coerce_temp(scr, *widen_to);
                    let call_arg = if widen_to.is_composite() {
                        CallArg::ByAddr(arg_p)
                    } else {
                        CallArg::ByValue(arg_p)
                    };
                    let pred_res = self.new_temp(Type::Bool);
                    self.emit(MirStmt::Call {
                        dst: Some(pred_res),
                        func: *func,
                        args: vec![call_arg],
                    });
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: pred_res,
                        true_bb: arm_bb,
                        false_bb: next_bb,
                    });
                    self.switch_to(next_bb);
                }
                TypedPattern::EnumVariant {
                    enum_id,
                    variant_idx,
                    bindings: _,
                } => {
                    let edef = &self.types.enums[enum_id.0];
                    let tag_ty = edef.tag_ty;
                    let tag_val = edef.variants[*variant_idx].tag_value;
                    let scr_tag = scr.project(0, tag_ty);
                    let lit = self.new_temp(tag_ty);
                    if tag_ty == Type::Trit {
                        self.emit(MirStmt::ConstTrit {
                            dst: lit,
                            value: tag_val as i8,
                        });
                    } else {
                        self.emit(MirStmt::ConstInt {
                            dst: lit,
                            value: tag_val,
                        });
                    }
                    let cmp = self.new_temp(Type::Bool);
                    self.emit(MirStmt::Binary {
                        dst: cmp,
                        op: BinaryOp::Eq,
                        lhs: scr_tag,
                        rhs: lit,
                    });
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: cmp,
                        true_bb: arm_bb,
                        false_bb: next_bb,
                    });
                    self.switch_to(next_bb);
                }
            }
        }

        let mut any_falls = false;
        for (idx, arm) in arms.iter().enumerate() {
            self.switch_to(arm_bbs[idx]);
            self.push_lexical_scope(&arm.pattern_owned_locals);
            match &arm.pattern {
                TypedPattern::EnumVariant { bindings, .. } => {
                    for &(off, bid_opt, bty) in bindings {
                        let src = scr.project(i64::from(off), bty);
                        if let Some(bid) = bid_opt {
                            let dst = self.var_place(bid, false, bty);
                            self.emit(MirStmt::Copy { dst, src });
                            if let Some(&flag) = self.drop_flags.get(&bid) {
                                self.emit(MirStmt::ConstBool {
                                    dst: flag,
                                    value: true,
                                });
                            }
                        }
                    }
                    if consumes_scrutinee {
                        for &(off, bid, bty) in bindings.iter().rev() {
                            if bid.is_none() {
                                self.emit_drop_place(scr.project(i64::from(off), bty), bty);
                            }
                        }
                    }
                }
                _ if consumes_scrutinee && self.types.needs_drop(scr.ty) => {
                    // Wildcard / predicate on owned scrutinee drops unconsumed scrutinee before arm body.
                    self.emit_drop_place(scr, scr.ty);
                }
                _ => {}
            }
            self.lower_match_arm_body(arm, expr_dst);
            self.pop_and_drop_cleanup_frame();
            if !self.terminated {
                any_falls = true;
                self.set_term(MirTerm::Goto(join_bb));
            }
        }

        if any_falls {
            self.switch_to(join_bb);
        } else {
            self.terminated = true;
        }
    }

    pub(super) fn coerce_temp(&mut self, src: Place, target: Type) -> Place {
        if src.ty == target {
            return src;
        }
        if matches!(src.ty, Type::Ptr(_)) && matches!(target, Type::Ptr(_)) {
            let d = self.new_temp(target);
            self.emit(MirStmt::Copy { dst: d, src });
            return d;
        }
        let d = self.new_temp(target);
        if src.ty.is_int() && target.is_int() {
            self.emit(MirStmt::WidenInt { dst: d, src });
        } else if src.ty.is_int() && target.is_float() {
            self.emit(MirStmt::IntToFloat { dst: d, src });
        } else if src.ty.is_float() && target.is_float() {
            self.emit(MirStmt::FloatCvt { dst: d, src });
        } else {
            unreachable!("invalid implicit widening in MIR");
        }
        d
    }
}
