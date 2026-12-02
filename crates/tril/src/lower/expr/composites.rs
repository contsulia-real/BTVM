use super::super::*;

impl<'a> LowerCtx<'a> {
    pub(super) fn lower_composite_expr(&mut self, expr: &TypedExpr, dst: Option<Place>) -> Place {
        match &expr.kind {
            TypedExprKind::StructLit {
                struct_id: _,
                fields,
            } => {
                let d = match dst {
                    Some(cand)
                        if self.is_temp_place(cand)
                            || !fields.iter().any(|(_, e)| {
                                self.expr_may_read_place(e, cand)
                                    || self.expr_may_mutate_place(e, cand)
                                    || self.expr_has_control_or_side_effects(e)
                            }) =>
                    {
                        cand
                    }
                    Some(_) | None => self.new_temp(expr.ty),
                };
                let pg = self.begin_partial_group();
                let mut completed = true;
                for (off, fexpr) in fields {
                    let fdst = d.project(i64::from(*off), fexpr.ty);
                    let res = self.lower_expr(fexpr, Some(fdst));
                    if self.terminated {
                        completed = false;
                        break;
                    }
                    if res != fdst {
                        self.emit(MirStmt::Copy {
                            dst: fdst,
                            src: res,
                        });
                    }
                    self.arm_partial_drop(pg, fdst, fexpr.ty);
                }
                self.disarm_partial_group(pg, completed && !self.terminated);
                if completed && !self.terminated && dst.is_none() {
                    self.register_temp_drop(d, expr.ty);
                }
                d
            }
            TypedExprKind::EnumConstruct {
                enum_id,
                variant_idx,
                args,
            } => {
                let d = match dst {
                    Some(cand)
                        if self.is_temp_place(cand)
                            || !args.iter().any(|(_, e)| {
                                self.expr_may_read_place(e, cand)
                                    || self.expr_may_mutate_place(e, cand)
                                    || self.expr_has_control_or_side_effects(e)
                            }) =>
                    {
                        cand
                    }
                    Some(_) | None => self.new_temp(expr.ty),
                };
                let edef = &self.types.enums[enum_id.0];
                let tag_ty = edef.tag_ty;
                let tag_dst = d.project(0, tag_ty);
                let vdef = &edef.variants[*variant_idx];
                if tag_ty == Type::Trit {
                    self.emit(MirStmt::ConstTrit {
                        dst: tag_dst,
                        value: vdef.tag_value as i8,
                    });
                } else {
                    self.emit(MirStmt::ConstInt {
                        dst: tag_dst,
                        value: vdef.tag_value,
                    });
                }
                let pg = self.begin_partial_group();
                let mut completed = true;
                for (off, aexpr) in args {
                    let adst = d.project(i64::from(*off), aexpr.ty);
                    let res = self.lower_expr(aexpr, Some(adst));
                    if self.terminated {
                        completed = false;
                        break;
                    }
                    if res != adst {
                        self.emit(MirStmt::Copy {
                            dst: adst,
                            src: res,
                        });
                    }
                    self.arm_partial_drop(pg, adst, aexpr.ty);
                }
                self.disarm_partial_group(pg, completed && !self.terminated);
                let tail_len = edef.max_payload_width_trits - vdef.payload_width_trits;
                if completed && !self.terminated && tail_len > 0 {
                    let tail_off = i64::from(edef.payload_offset_trits + vdef.payload_width_trits);
                    self.emit(MirStmt::ZeroRange {
                        dst: d,
                        offset_trits: tail_off,
                        len_trits: tail_len,
                    });
                }
                if completed && !self.terminated && dst.is_none() {
                    self.register_temp_drop(d, expr.ty);
                }
                d
            }
            TypedExprKind::VecLit { vec_id, elems } => {
                if elems.is_empty() {
                    return self.alloc_dst(dst, expr.ty);
                }
                let elem_w = self.types.vec_def(*vec_id).elem_width_trits;
                let d = match dst {
                    Some(cand)
                        if self.is_temp_place(cand)
                            || !elems.iter().any(|e| {
                                self.expr_may_read_place(e, cand)
                                    || self.expr_may_mutate_place(e, cand)
                                    || self.expr_has_control_or_side_effects(e)
                            }) =>
                    {
                        cand
                    }
                    Some(_) | None => self.new_temp(expr.ty),
                };
                let pg = self.begin_partial_group();
                let mut completed = true;
                for (i, e) in elems.iter().enumerate() {
                    let edst = d.project(i64::from(i as u32 * elem_w), e.ty);
                    let res = self.lower_expr(e, Some(edst));
                    if self.terminated {
                        completed = false;
                        break;
                    }
                    if res != edst && self.types.width_trits(e.ty) > 0 {
                        self.emit(MirStmt::Copy {
                            dst: edst,
                            src: res,
                        });
                    }
                    self.arm_partial_drop(pg, edst, e.ty);
                }
                self.disarm_partial_group(pg, completed && !self.terminated);
                if completed && !self.terminated && dst.is_none() {
                    self.register_temp_drop(d, expr.ty);
                }
                d
            }
            TypedExprKind::VecRepeat { vec_id, value, len } => {
                let vdef = self.types.vec_def(*vec_id);
                if *len == 0 {
                    let _ = self.lower_expr(value, None);
                    return self.alloc_dst(dst, expr.ty);
                }
                match &value.kind {
                    TypedExprKind::IntConst(v) => {
                        let d = self.alloc_dst(dst, expr.ty);
                        self.emit(MirStmt::VecFillConstInt {
                            dst: d,
                            value: *v,
                            elem_ty: vdef.elem,
                            len: *len,
                        });
                        d
                    }
                    TypedExprKind::TritConst(v) => {
                        let d = self.alloc_dst(dst, expr.ty);
                        self.emit(MirStmt::VecFillConstTrit {
                            dst: d,
                            value: *v,
                            len: *len,
                        });
                        d
                    }
                    TypedExprKind::BoolConst(v) => {
                        let d = self.alloc_dst(dst, expr.ty);
                        self.emit(MirStmt::VecFillConstBool {
                            dst: d,
                            value: *v,
                            len: *len,
                        });
                        d
                    }
                    _ => {
                        let d = match dst {
                            Some(cand)
                                if self.is_temp_place(cand)
                                    || (!self.expr_may_read_place(value, cand)
                                        && !self.expr_may_mutate_place(value, cand)
                                        && !self.expr_has_control_or_side_effects(value)) =>
                            {
                                cand
                            }
                            _ => self.new_temp(expr.ty),
                        };
                        if *len == 1 && self.types.needs_drop(vdef.elem) {
                            let res = self.lower_expr(value, Some(d.project(0, vdef.elem)));
                            if self.terminated {
                                return d;
                            }
                            if res != d.project(0, vdef.elem)
                                && self.types.width_trits(vdef.elem) > 0
                            {
                                self.emit(MirStmt::Copy {
                                    dst: d.project(0, vdef.elem),
                                    src: res,
                                });
                            }
                        } else {
                            let elem_p = self.lower_expr(value, None);
                            if self.terminated {
                                return d;
                            }
                            self.emit(MirStmt::VecRepeatCopy {
                                dst: d,
                                elem: elem_p,
                                elem_width_trits: vdef.elem_width_trits,
                                len: *len,
                            });
                        }
                        if dst.is_none() {
                            self.register_temp_drop(d, expr.ty);
                        }
                        d
                    }
                }
            }
            TypedExprKind::Index {
                target,
                index,
                len,
                elem_width_trits,
                const_index,
            } => {
                let mut base_p = if let Some(bp) = self.try_expr_place(target) {
                    bp
                } else {
                    self.lower_expr(target, None)
                };
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let src = if let Some(k) = const_index {
                    base_p.project(i64::from(k * elem_width_trits), expr.ty)
                } else {
                    if !self.types.is_move(base_p.ty) && self.expr_may_mutate_place(index, base_p) {
                        let pinned = self.new_temp(base_p.ty);
                        self.emit(MirStmt::Copy {
                            dst: pinned,
                            src: base_p,
                        });
                        base_p = pinned;
                    }
                    let idx_p = self.lower_expr(index, None);
                    if self.terminated {
                        return self.alloc_dst(dst, expr.ty);
                    }
                    self.emit(MirStmt::BoundsCheck {
                        index: idx_p,
                        len: *len,
                    });
                    let ptr_p = self.new_temp(Type::I27);
                    let PlaceRoot::Local(ptr_lid) = ptr_p.root else {
                        unreachable!();
                    };
                    if let PlaceRoot::Local(base_lid) = base_p.root
                        && self.temp_locals.contains(&base_lid)
                    {
                        self.addr_taken_temps.insert(base_lid);
                    }
                    self.emit(MirStmt::IndexAddr {
                        dst_ptr: ptr_p,
                        base: base_p,
                        index: idx_p,
                        stride_trits: *elem_width_trits,
                    });
                    Place::indirect_local(ptr_lid, expr.ty)
                };
                if let Some(d) = dst {
                    if d != src && self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else {
                    src
                }
            }
            TypedExprKind::VecSum { vec, vec_id } => {
                let vdef = self.types.vec_def(*vec_id);
                let src = self.lower_expr(vec, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::VecSum {
                    dst: d,
                    src,
                    elem_ty: vdef.elem,
                    len: vdef.len,
                });
                d
            }
            TypedExprKind::VecLen { vec, len } => {
                if self.expr_has_control_or_side_effects(vec) {
                    let _ = self.lower_expr(vec, None);
                    if self.terminated {
                        return self.alloc_dst(dst, expr.ty);
                    }
                }
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstInt {
                    dst: d,
                    value: i64::from(*len),
                });
                d
            }
            TypedExprKind::VecDot { lhs, rhs, vec_id } => {
                let vdef = self.types.vec_def(*vec_id);
                let mut l = self.lower_expr(lhs, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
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
                    return self.alloc_dst(dst, expr.ty);
                }
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::VecDot {
                    dst: d,
                    lhs: l,
                    rhs: r,
                    elem_ty: vdef.elem,
                    len: vdef.len,
                });
                d
            }
            TypedExprKind::VecTDot {
                lhs,
                rhs,
                int_vec_id,
                int_is_lhs,
            } => {
                let vdef = self.types.vec_def(*int_vec_id);
                let mut l = self.lower_expr(lhs, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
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
                    return self.alloc_dst(dst, expr.ty);
                }
                let (int_vec, trit_vec) = if *int_is_lhs { (l, r) } else { (r, l) };
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::VecTDot {
                    dst: d,
                    int_vec,
                    trit_vec,
                    elem_ty: vdef.elem,
                    len: vdef.len,
                });
                d
            }
            TypedExprKind::VecSelect3 {
                mask,
                neg,
                zero,
                pos,
                vec_id,
            } => {
                let vdef = self.types.vec_def(*vec_id);
                let mut m = self.lower_expr(mask, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if self.expr_may_mutate_place(neg, m)
                    || self.expr_may_mutate_place(zero, m)
                    || self.expr_may_mutate_place(pos, m)
                {
                    let pinned = self.new_temp(m.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: m,
                    });
                    m = pinned;
                }
                let mut n = self.lower_expr(neg, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if self.expr_may_mutate_place(zero, n) || self.expr_may_mutate_place(pos, n) {
                    let pinned = self.new_temp(n.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: n,
                    });
                    n = pinned;
                }
                let mut z = self.lower_expr(zero, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if self.expr_may_mutate_place(pos, z) {
                    let pinned = self.new_temp(z.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: z,
                    });
                    z = pinned;
                }
                let p = self.lower_expr(pos, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let d = self.alloc_dst(dst, expr.ty);
                if vdef.len > 0 {
                    let target = if self.can_write_vec_op_directly(d, &[m, n, z, p]) {
                        d
                    } else {
                        self.new_temp(d.ty)
                    };
                    self.emit(MirStmt::VecSelect3 {
                        dst: target,
                        mask: m,
                        neg: n,
                        zero: z,
                        pos: p,
                        elem_ty: vdef.elem,
                        len: vdef.len,
                    });
                    if target != d && self.types.width_trits(d.ty) > 0 {
                        self.emit(MirStmt::Copy {
                            dst: d,
                            src: target,
                        });
                    }
                }
                d
            }
            _ => unreachable!("non-composite expr passed to lower_composite_expr"),
        }
    }
}
