use super::super::*;

impl<'a> LowerCtx<'a> {
    pub(super) fn lower_ops_call_expr(&mut self, expr: &TypedExpr, dst: Option<Place>) -> Place {
        let need_place = expr.ty != Type::Unit;
        match &expr.kind {
            TypedExprKind::Cmp3 { lhs, rhs } => {
                let d = self.alloc_dst(dst, expr.ty);
                let mut l = self.lower_expr(lhs, None);
                if self.terminated {
                    return d;
                }
                if self.expr_may_mutate_place(rhs, l) {
                    let pinned = self.new_temp(l.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: l,
                    });
                    l = pinned;
                }
                let r = self.lower_expr(rhs, None);
                if self.terminated {
                    return d;
                }
                self.emit(MirStmt::Cmp3 {
                    dst: d,
                    lhs: l,
                    rhs: r,
                });
                d
            }
            TypedExprKind::Unary { op, expr: inner } => {
                let d = self.alloc_dst(dst, expr.ty);
                let inner_dst =
                    if !self.is_temp_place(d) && self.expr_has_control_or_side_effects(inner) {
                        None
                    } else {
                        Some(d)
                    };
                let src = self.lower_expr(inner, inner_dst);
                if self.terminated {
                    return d;
                }
                if let Type::Vec(vid) = expr.ty {
                    let vdef = self.types.vec_def(vid);
                    if vdef.len > 0 {
                        let target = if self.can_write_vec_op_directly(d, &[src]) {
                            d
                        } else {
                            self.new_temp(d.ty)
                        };
                        self.emit(MirStmt::VecUnary {
                            dst: target,
                            op: *op,
                            src,
                            elem_ty: vdef.elem,
                            len: vdef.len,
                        });
                        if target != d {
                            self.emit(MirStmt::Copy {
                                dst: d,
                                src: target,
                            });
                        }
                    }
                } else {
                    self.emit(MirStmt::Unary {
                        dst: d,
                        op: *op,
                        src,
                    });
                }
                d
            }
            TypedExprKind::Binary { op, lhs, rhs } => {
                if *op == BinaryOp::BoolAnd || *op == BinaryOp::BoolOr {
                    let d = self.alloc_dst(dst, expr.ty);
                    let l_place = self.lower_expr(lhs, None);
                    if self.terminated {
                        return d;
                    }
                    let short_bb = self.new_block();
                    let rhs_bb = self.new_block();
                    let join_bb = self.new_block();
                    if *op == BinaryOp::BoolAnd {
                        self.set_term(MirTerm::BranchBool {
                            cond: l_place,
                            true_bb: rhs_bb,
                            false_bb: short_bb,
                        });
                        self.switch_to(short_bb);
                        self.emit(MirStmt::ConstBool {
                            dst: d,
                            value: false,
                        });
                        self.set_term(MirTerm::Goto(join_bb));
                    } else {
                        self.set_term(MirTerm::BranchBool {
                            cond: l_place,
                            true_bb: short_bb,
                            false_bb: rhs_bb,
                        });
                        self.switch_to(short_bb);
                        self.emit(MirStmt::ConstBool {
                            dst: d,
                            value: true,
                        });
                        self.set_term(MirTerm::Goto(join_bb));
                    }
                    self.switch_to(rhs_bb);
                    let r_place = self.lower_expr(rhs, Some(d));
                    if !self.terminated {
                        if r_place != d {
                            self.emit(MirStmt::Copy {
                                dst: d,
                                src: r_place,
                            });
                        }
                        self.set_term(MirTerm::Goto(join_bb));
                    }
                    self.switch_to(join_bb);
                    return d;
                }

                // Unit-only enum == / != compares tag slots directly.
                if matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                    && let Type::Enum(eid) = lhs.ty
                {
                    let tag_ty = self.types.enums[eid.0].tag_ty;
                    let d = self.alloc_dst(dst, expr.ty);
                    let mut l_enum = self.lower_expr(lhs, None);
                    if self.terminated {
                        return d;
                    }
                    if self.expr_may_mutate_place(rhs, l_enum) {
                        let pinned = self.new_temp(l_enum.ty);
                        self.emit(MirStmt::Copy {
                            dst: pinned,
                            src: l_enum,
                        });
                        l_enum = pinned;
                    }
                    let r_enum = self.lower_expr(rhs, None);
                    if self.terminated {
                        return d;
                    }
                    self.emit(MirStmt::Binary {
                        dst: d,
                        op: *op,
                        lhs: l_enum.project(0, tag_ty),
                        rhs: r_enum.project(0, tag_ty),
                    });
                    return d;
                }

                let d = self.alloc_dst(dst, expr.ty);
                let rhs_has_effects = self.expr_has_control_or_side_effects(rhs);
                let safe_d_target = self.is_temp_place(d) || !rhs_has_effects;
                let l_dst = if safe_d_target
                    && !self.expr_may_read_place(rhs, d)
                    && lhs.ty == d.ty
                    && !matches!(
                        lhs.kind,
                        TypedExprKind::Var { .. }
                            | TypedExprKind::FieldAccess { .. }
                            | TypedExprKind::Index { .. }
                    ) {
                    Some(d)
                } else {
                    None
                };
                let mut l = self.lower_expr(lhs, l_dst);
                if self.terminated {
                    return d;
                }
                if self.expr_may_mutate_place(rhs, l) {
                    let pinned = self.new_temp(l.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: l,
                    });
                    l = pinned;
                }
                let r_dst = if safe_d_target
                    && rhs.ty == d.ty
                    && !self.places_may_alias(l, d)
                    && !matches!(
                        rhs.kind,
                        TypedExprKind::Var { .. }
                            | TypedExprKind::FieldAccess { .. }
                            | TypedExprKind::Index { .. }
                    ) {
                    Some(d)
                } else {
                    None
                };
                let r = self.lower_expr(rhs, r_dst);
                if self.terminated {
                    return d;
                }
                if let Type::Vec(vid) = expr.ty {
                    let vdef = self.types.vec_def(vid);
                    if vdef.len > 0 {
                        let target = if self.can_write_vec_op_directly(d, &[l, r]) {
                            d
                        } else {
                            self.new_temp(d.ty)
                        };
                        self.emit(MirStmt::VecBinary {
                            dst: target,
                            op: *op,
                            lhs: l,
                            rhs: r,
                            elem_ty: vdef.elem,
                            len: vdef.len,
                        });
                        if target != d {
                            self.emit(MirStmt::Copy {
                                dst: d,
                                src: target,
                            });
                        }
                    }
                } else {
                    self.emit(MirStmt::Binary {
                        dst: d,
                        op: *op,
                        lhs: l,
                        rhs: r,
                    });
                }
                d
            }
            TypedExprKind::Cast {
                kind: _,
                expr: inner,
                from_ty,
            } => {
                let d = self.alloc_dst(dst, expr.ty);
                let to_ty = expr.ty;
                if *from_ty == to_ty
                    || matches!((from_ty, to_ty), (Type::IfaceView(..), Type::IfaceView(..)))
                    || matches!((from_ty, to_ty), (Type::Func(..), Type::Func(..)))
                {
                    let inner_dst =
                        if !self.is_temp_place(d) && self.expr_has_control_or_side_effects(inner) {
                            None
                        } else {
                            Some(d)
                        };
                    let s = self.lower_expr(inner, inner_dst);
                    if self.terminated {
                        return d;
                    }
                    if s != d {
                        self.emit(MirStmt::Copy { dst: d, src: s });
                    }
                    return d;
                }
                let src = self.lower_expr(inner, None);
                if self.terminated {
                    return d;
                }
                if *from_ty == Type::Bool && to_ty == Type::Trit {
                    self.emit(MirStmt::BoolToTrit { dst: d, src });
                } else if (matches!(from_ty, Type::Ptr(_))
                    && (to_ty == Type::I27 || matches!(to_ty, Type::Ptr(_))))
                    || (*from_ty == Type::I27 && matches!(to_ty, Type::Ptr(_)))
                {
                    if src != d {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                } else if from_ty.is_int() && to_ty.is_int() {
                    if self.types.width_trits(to_ty) > self.types.width_trits(*from_ty) {
                        self.emit(MirStmt::WidenInt { dst: d, src });
                    } else {
                        self.emit(MirStmt::NarrowInt { dst: d, src });
                    }
                } else if from_ty.is_int() && to_ty.is_float() {
                    self.emit(MirStmt::IntToFloat { dst: d, src });
                } else if from_ty.is_float() && to_ty.is_int() {
                    self.emit(MirStmt::FloatToInt { dst: d, src });
                } else if from_ty.is_float() && to_ty.is_float() {
                    self.emit(MirStmt::FloatCvt { dst: d, src });
                } else {
                    unreachable!("checked cast")
                }
                d
            }
            TypedExprKind::MakeIfaceView {
                expr: inner,
                vtable_id,
                is_var,
            } => {
                let out = self.alloc_dst(dst, expr.ty);
                if *is_var || expr_has_addr_place(inner) {
                    let addr_p = self.lower_expr_addr_place(inner);
                    if self.terminated {
                        return out;
                    }
                    self.emit(MirStmt::AddrOf {
                        dst: out.project(0, Type::I27),
                        src: addr_p,
                    });
                } else {
                    let tmp = self.new_temp(inner.ty);
                    if let PlaceRoot::Local(tid) = tmp.root {
                        self.addr_taken_temps.insert(tid);
                    }
                    let val = self.lower_expr(inner, Some(tmp));
                    if self.terminated {
                        return out;
                    }
                    if val != tmp && self.types.width_trits(inner.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: tmp, src: val });
                    }
                    self.register_temp_drop(tmp, inner.ty);
                    self.emit(MirStmt::AddrOf {
                        dst: out.project(0, Type::I27),
                        src: tmp,
                    });
                }
                self.emit(MirStmt::VtableAddr {
                    dst: out.project(27, Type::I27),
                    vtable_id: *vtable_id,
                });
                out
            }
            TypedExprKind::MakeClosure { func, env, .. } => {
                let out = self.alloc_dst(dst, expr.ty);
                if let Some(env_expr) = env {
                    let env_tmp = self.new_temp(env_expr.ty);
                    if let PlaceRoot::Local(tid) = env_tmp.root {
                        self.addr_taken_temps.insert(tid);
                    }
                    let val = self.lower_expr(env_expr, Some(env_tmp));
                    if self.terminated {
                        return out;
                    }
                    if val != env_tmp && self.types.width_trits(env_expr.ty) > 0 {
                        self.emit(MirStmt::Copy {
                            dst: env_tmp,
                            src: val,
                        });
                    }
                    self.emit(MirStmt::AddrOf {
                        dst: out.project(0, Type::I27),
                        src: env_tmp,
                    });
                } else {
                    self.emit(MirStmt::ConstInt {
                        dst: out.project(0, Type::I27),
                        value: -btvm::core::H,
                    });
                }
                self.emit(MirStmt::FuncAddr {
                    dst: out.project(27, Type::I27),
                    func: *func,
                });
                out
            }
            TypedExprKind::ClosureCall {
                callee,
                func_ty,
                args,
            } => {
                let layout = compute_func_call_layout(self.types, *func_ty);
                let mut callee_p = self.lower_expr(callee, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let params = &self.types.func_type_def(*func_ty).params;
                if !self.is_temp_place(callee_p)
                    && args.iter().zip(params).any(|(arg, (mode, _))| {
                        self.argument_may_mutate_place(
                            arg,
                            *mode == crate::ast::ParamMode::Var,
                            callee_p,
                        )
                    })
                {
                    let snapshot = self.new_temp(callee.ty);
                    self.emit(MirStmt::Copy {
                        dst: snapshot,
                        src: callee_p,
                    });
                    callee_p = snapshot;
                }
                let pg = self.begin_partial_group();
                let mut completed = true;
                let mut arg_entries: Vec<(Place, bool)> = Vec::with_capacity(args.len());
                for (i, (arg, mp)) in args.iter().zip(&layout.params).enumerate() {
                    let is_var = params[i].0 == crate::ast::ParamMode::Var;
                    let is_move = params[i].0 == crate::ast::ParamMode::Move;
                    let is_indirect = mp.is_indirect;
                    let mut p = if is_var {
                        self.lower_expr_addr_place(arg)
                    } else if is_move && self.types.needs_drop(mp.ty) {
                        let move_tmp = self.new_temp(mp.ty);
                        let res = self.lower_expr(arg, Some(move_tmp));
                        if self.terminated {
                            completed = false;
                            break;
                        }
                        if res != move_tmp && self.types.width_trits(mp.ty) > 0 {
                            self.emit(MirStmt::Copy {
                                dst: move_tmp,
                                src: res,
                            });
                        }
                        self.arm_partial_drop(pg, move_tmp, mp.ty);
                        move_tmp
                    } else {
                        self.lower_expr(arg, None)
                    };
                    if self.terminated {
                        completed = false;
                        break;
                    }
                    if !is_var
                        && !is_move
                        && !self.types.is_move(p.ty)
                        && args[i + 1..]
                            .iter()
                            .any(|later| self.expr_may_mutate_place(later, p))
                    {
                        let pinned = self.new_temp(p.ty);
                        self.emit(MirStmt::Copy {
                            dst: pinned,
                            src: p,
                        });
                        p = pinned;
                    }
                    arg_entries.push((p, is_indirect));
                }
                self.disarm_partial_group(pg, completed && !self.terminated);
                if !completed || self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let call_args: Vec<CallArg> = arg_entries
                    .iter()
                    .map(|&(p, is_ind)| {
                        if is_ind {
                            CallArg::ByAddr(p)
                        } else {
                            CallArg::ByValue(p)
                        }
                    })
                    .collect();
                if layout.has_sret {
                    let sret_dst = self.new_temp(layout.return_type);
                    self.emit(MirStmt::ClosureCall {
                        dst: Some(sret_dst),
                        callee: callee_p,
                        func_ty: *func_ty,
                        args: call_args,
                    });
                    if dst.is_none() {
                        self.register_temp_drop(sret_dst, layout.return_type);
                    }
                    sret_dst
                } else {
                    let call_dst = if layout.return_type == Type::Unit {
                        None
                    } else if need_place {
                        Some(self.alloc_dst(dst, expr.ty))
                    } else {
                        None
                    };
                    self.emit(MirStmt::ClosureCall {
                        dst: call_dst,
                        callee: callee_p,
                        func_ty: *func_ty,
                        args: call_args,
                    });
                    call_dst.unwrap_or(Place::return_slot(Type::Unit))
                }
            }
            TypedExprKind::IfaceCall {
                receiver,
                iface_id,
                method_idx,
                args,
            } => {
                let layout = compute_iface_call_layout(self.types, *iface_id, *method_idx);
                let mut recv_p = self.lower_expr(receiver, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let params = &self.types.ifaces[iface_id.0].methods[*method_idx].params;
                if !self.is_temp_place(recv_p)
                    && args.iter().zip(params).any(|(arg, (mode, _))| {
                        self.argument_may_mutate_place(
                            arg,
                            *mode == crate::ast::ParamMode::Var,
                            recv_p,
                        )
                    })
                {
                    let snapshot = self.new_temp(receiver.ty);
                    self.emit(MirStmt::Copy {
                        dst: snapshot,
                        src: recv_p,
                    });
                    recv_p = snapshot;
                }
                let pg = self.begin_partial_group();
                let mut completed = true;
                let mut arg_entries: Vec<(Place, bool)> = Vec::with_capacity(args.len());
                for (i, (arg, mp)) in args.iter().zip(&layout.params).enumerate() {
                    let is_var = params[i].0 == crate::ast::ParamMode::Var;
                    let is_move = params[i].0 == crate::ast::ParamMode::Move;
                    let is_indirect = mp.is_indirect;
                    let mut p = if is_var {
                        self.lower_expr_addr_place(arg)
                    } else if is_move && self.types.needs_drop(mp.ty) {
                        let move_tmp = self.new_temp(mp.ty);
                        let res = self.lower_expr(arg, Some(move_tmp));
                        if self.terminated {
                            completed = false;
                            break;
                        }
                        if res != move_tmp && self.types.width_trits(mp.ty) > 0 {
                            self.emit(MirStmt::Copy {
                                dst: move_tmp,
                                src: res,
                            });
                        }
                        self.arm_partial_drop(pg, move_tmp, mp.ty);
                        move_tmp
                    } else {
                        self.lower_expr(arg, None)
                    };
                    if self.terminated {
                        completed = false;
                        break;
                    }
                    if !is_var
                        && !is_move
                        && !self.types.is_move(p.ty)
                        && args[i + 1..]
                            .iter()
                            .any(|later| self.expr_may_mutate_place(later, p))
                    {
                        let pinned = self.new_temp(p.ty);
                        self.emit(MirStmt::Copy {
                            dst: pinned,
                            src: p,
                        });
                        p = pinned;
                    }
                    arg_entries.push((p, is_indirect));
                }

                self.disarm_partial_group(pg, completed && !self.terminated);
                if !completed || self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }

                let call_args: Vec<CallArg> = arg_entries
                    .iter()
                    .map(|&(p, is_ind)| {
                        if is_ind {
                            CallArg::ByAddr(p)
                        } else {
                            CallArg::ByValue(p)
                        }
                    })
                    .collect();

                if layout.has_sret {
                    let safe_dst = dst.filter(|&cand| {
                        self.is_temp_place(cand)
                            || (!matches!(
                                cand.root,
                                PlaceRoot::Global(_)
                                    | PlaceRoot::IndirectParam(_)
                                    | PlaceRoot::IndirectLocal(_)
                            ) && !self.expr_may_read_place(receiver, cand)
                                && !self.expr_may_mutate_place(receiver, cand)
                                && !self.places_may_alias(recv_p, cand)
                                && !args.iter().any(|a| {
                                    self.expr_may_read_place(a, cand)
                                        || self.expr_may_mutate_place(a, cand)
                                })
                                && !arg_entries
                                    .iter()
                                    .any(|&(ap, _)| self.places_may_alias(ap, cand)))
                    });
                    let sret_dst = match safe_dst {
                        Some(d) => d,
                        None => self.new_temp(layout.return_type),
                    };
                    self.emit(MirStmt::IfaceCall {
                        dst: Some(sret_dst),
                        receiver: recv_p,
                        iface_id: *iface_id,
                        method_idx: *method_idx,
                        args: call_args,
                    });
                    if dst.is_none() {
                        self.register_temp_drop(sret_dst, layout.return_type);
                    }
                    sret_dst
                } else {
                    let call_dst = if layout.return_type == Type::Unit {
                        None
                    } else if need_place {
                        Some(self.alloc_dst(dst, expr.ty))
                    } else {
                        None
                    };
                    self.emit(MirStmt::IfaceCall {
                        dst: call_dst,
                        receiver: recv_p,
                        iface_id: *iface_id,
                        method_idx: *method_idx,
                        args: call_args,
                    });
                    call_dst.unwrap_or(Place::return_slot(Type::Unit))
                }
            }
            TypedExprKind::Call { func, args } => {
                let callee_info = &self.func_ios[func.0];
                let ret_ty = callee_info.return_type;
                let callee_params = &callee_info.params;

                let pg = self.begin_partial_group();
                let mut completed = true;
                let mut arg_entries: Vec<(Place, bool)> = Vec::with_capacity(args.len());
                for (i, (arg, &(pty, is_var, is_move))) in
                    args.iter().zip(callee_params).enumerate()
                {
                    let is_indirect = is_var || pty.is_composite();
                    // Composite `self` borrows the receiver's storage, including
                    // when it is reached through a pointer.
                    let borrow_self =
                        i == 0 && callee_info.has_self && pty.is_composite() && !is_move;
                    let mut p = if is_var || (borrow_self && expr_has_addr_place(arg)) {
                        self.lower_expr_addr_place(arg)
                    } else if is_move && self.types.needs_drop(pty) {
                        let move_tmp = self.new_temp(pty);
                        let res = self.lower_expr(arg, Some(move_tmp));
                        if self.terminated {
                            completed = false;
                            break;
                        }
                        if res != move_tmp && self.types.width_trits(pty) > 0 {
                            self.emit(MirStmt::Copy {
                                dst: move_tmp,
                                src: res,
                            });
                        }
                        self.arm_partial_drop(pg, move_tmp, pty);
                        move_tmp
                    } else {
                        self.lower_expr(arg, None)
                    };
                    if self.terminated {
                        completed = false;
                        break;
                    }
                    if !is_var
                        && !is_move
                        && !self.types.is_move(p.ty)
                        && args[i + 1..]
                            .iter()
                            .any(|later| self.expr_may_mutate_place(later, p))
                    {
                        let pinned = self.new_temp(p.ty);
                        self.emit(MirStmt::Copy {
                            dst: pinned,
                            src: p,
                        });
                        p = pinned;
                    }
                    arg_entries.push((p, is_indirect));
                }

                self.disarm_partial_group(pg, completed && !self.terminated);
                if !completed || self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }

                let call_args: Vec<CallArg> = arg_entries
                    .iter()
                    .map(|&(p, is_ind)| {
                        if is_ind {
                            CallArg::ByAddr(p)
                        } else {
                            CallArg::ByValue(p)
                        }
                    })
                    .collect();

                if callee_info.has_sret {
                    // §6.1 Anti-alias sret rule: if caller destination may overlap any input or global,
                    // allocate a fresh temporary sret slot!
                    let safe_dst = dst.filter(|&cand| {
                        self.is_temp_place(cand)
                            || (!matches!(
                                cand.root,
                                PlaceRoot::Global(_)
                                    | PlaceRoot::IndirectParam(_)
                                    | PlaceRoot::IndirectLocal(_)
                            ) && !args.iter().any(|a| {
                                self.expr_may_read_place(a, cand)
                                    || self.expr_may_mutate_place(a, cand)
                            }) && !arg_entries
                                .iter()
                                .any(|&(ap, _)| self.places_may_alias(ap, cand)))
                    });
                    let sret_dst = match safe_dst {
                        Some(d) => d,
                        None => self.new_temp(ret_ty),
                    };
                    self.emit(MirStmt::Call {
                        dst: Some(sret_dst),
                        func: *func,
                        args: call_args,
                    });
                    if dst.is_none() {
                        self.register_temp_drop(sret_dst, ret_ty);
                    }
                    sret_dst
                } else {
                    let call_dst = if ret_ty == Type::Unit {
                        None
                    } else if need_place {
                        Some(self.alloc_dst(dst, expr.ty))
                    } else {
                        None
                    };
                    self.emit(MirStmt::Call {
                        dst: call_dst,
                        func: *func,
                        args: call_args,
                    });
                    call_dst.unwrap_or(Place::return_slot(Type::Unit))
                }
            }
            _ => unreachable!("non-op/call expr passed to lower_ops_call_expr"),
        }
    }
}
