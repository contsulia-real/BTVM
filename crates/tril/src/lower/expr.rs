//! Submodule extracted from parent module.

use super::*;

impl<'a> LowerCtx<'a> {
    pub(super) fn alloc_dst(&mut self, dst: Option<Place>, ty: Type) -> Place {
        match dst {
            Some(d) => d,
            None => self.new_temp(ty),
        }
    }

    pub(super) fn lower_expr(&mut self, expr: &TypedExpr, dst: Option<Place>) -> Place {
        let need_place = expr.ty != Type::Unit;

        match &expr.kind {
            TypedExprKind::Try {
                expr: inner,
                result_enum,
                ok_ty,
                err_ty,
                convert_err,
            } => {
                let slot = self.new_temp(Type::Enum(*result_enum));
                let res = self.lower_expr(inner, Some(slot));
                let out = self.alloc_dst(dst, *ok_ty);
                if self.terminated {
                    return out;
                }
                if res != slot {
                    self.emit(MirStmt::Copy {
                        dst: slot,
                        src: res,
                    });
                }
                let ok_tag = self.new_temp(Type::Trit);
                self.emit(MirStmt::ConstTrit {
                    dst: ok_tag,
                    value: -1,
                });
                let cond = self.new_temp(Type::Bool);
                self.emit(MirStmt::Binary {
                    dst: cond,
                    op: BinaryOp::Eq,
                    lhs: slot.project(0, Type::Trit),
                    rhs: ok_tag,
                });
                let ok = self.new_block();
                let err = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond,
                    true_bb: ok,
                    false_bb: err,
                });
                self.switch_to(err);
                let ret = Place::sret_ptr(self.func_ret_ty);
                self.emit(MirStmt::ConstTrit {
                    dst: ret.project(0, Type::Trit),
                    value: 0,
                });
                let written_width = if let Some(from_fn) = convert_err {
                    let from_info = &self.func_ios[from_fn.0];
                    let ret_err_ty = from_info.return_type;
                    let arg_src = slot.project(1, *err_ty);
                    let arg_val = if from_info.params[0].1 || err_ty.is_composite() {
                        CallArg::ByAddr(arg_src)
                    } else {
                        CallArg::ByValue(arg_src)
                    };
                    let err_dst = ret.project(1, ret_err_ty);
                    self.emit(MirStmt::Call {
                        dst: Some(err_dst),
                        func: *from_fn,
                        args: vec![arg_val],
                    });
                    self.types.width_trits(ret_err_ty)
                } else {
                    let width = self.types.width_trits(*err_ty);
                    if width > 0 {
                        self.emit(MirStmt::Copy {
                            dst: ret.project(1, *err_ty),
                            src: slot.project(1, *err_ty),
                        });
                    }
                    width
                };
                let tail = self.types.width_trits(self.func_ret_ty) - 1 - written_width;
                if tail > 0 {
                    self.emit(MirStmt::ZeroRange {
                        dst: ret,
                        offset_trits: i64::from(1 + written_width),
                        len_trits: tail,
                    });
                }
                self.unwind_cleanups_from(0);
                self.set_term(MirTerm::Return);
                self.switch_to(ok);
                if self.types.width_trits(*ok_ty) > 0 {
                    self.emit(MirStmt::Copy {
                        dst: out,
                        src: slot.project(1, *ok_ty),
                    });
                }
                if dst.is_none() {
                    self.register_temp_drop(out, *ok_ty);
                }
                out
            }
            TypedExprKind::StringLit(bytes) => {
                let out = self.alloc_dst(dst, Type::String);
                self.emit(MirStmt::ConstString {
                    dst: out,
                    bytes: bytes.clone(),
                });
                if dst.is_none() {
                    self.register_temp_drop(out, Type::String);
                }
                out
            }
            TypedExprKind::StringOp { op, args } => self.lower_string_op(*op, args, dst, expr.ty),
            TypedExprKind::ListOp { op, list_id, args } => {
                self.lower_list_op(*op, *list_id, args, dst, expr.ty)
            }
            TypedExprKind::MakeSlice { elems, slice_id } => {
                let out = self.alloc_dst(dst, expr.ty);
                let elem = self.types.slice_def(*slice_id).elem;
                let len = elems.len() as u32;
                if len == 0 {
                    self.emit(MirStmt::ConstInt {
                        dst: out.project(0, Type::I27),
                        value: -btvm::core::H,
                    });
                } else {
                    let stride = self.types.width_trits(elem);
                    let storage_ty = if stride == 0 {
                        // Zero-width elements still have an address for method receivers.
                        Type::I27
                    } else {
                        Type::Vec(
                            self.types
                                .find_vec(elem, len)
                                .expect("checked slice pack layout"),
                        )
                    };
                    let buf = self.new_temp(storage_ty);
                    let PlaceRoot::Local(tid) = buf.root else {
                        unreachable!()
                    };
                    self.addr_taken_temps.insert(tid);
                    for (i, e) in elems.iter().enumerate() {
                        // A destination-free read leaves lvalues borrowed and arms the
                        // owning temporary's full-expression cleanup (also on early '?').
                        let value = self.lower_expr(e, None);
                        if self.terminated {
                            return out;
                        }
                        if stride != 0 {
                            self.emit(MirStmt::Copy {
                                dst: buf.project(i as i64 * i64::from(stride), elem),
                                src: value,
                            });
                        }
                    }
                    self.emit(MirStmt::AddrOf {
                        dst: out.project(0, Type::I27),
                        src: buf,
                    });
                }
                self.emit(MirStmt::ConstInt {
                    dst: out.project(27, Type::I27),
                    value: i64::from(len),
                });
                out
            }
            TypedExprKind::SpreadSlice { source, slice_id } => {
                let out = self.alloc_dst(dst, Type::Slice(*slice_id));
                let src = if expr_has_addr_place(source) {
                    self.lower_expr_addr_place(source)
                } else {
                    self.lower_expr(source, None)
                };
                if self.terminated {
                    return out;
                }
                match source.ty {
                    Type::Vec(vid) => {
                        let len = self.types.vec_def(vid).len;
                        if len == 0 {
                            self.emit(MirStmt::ConstInt {
                                dst: out.project(0, Type::I27),
                                value: -btvm::core::H,
                            });
                        } else {
                            if let PlaceRoot::Local(tid) = src.root {
                                self.addr_taken_temps.insert(tid);
                            }
                            self.emit(MirStmt::AddrOf {
                                dst: out.project(0, Type::I27),
                                src,
                            });
                        }
                        self.emit(MirStmt::ConstInt {
                            dst: out.project(27, Type::I27),
                            value: i64::from(len),
                        });
                    }
                    Type::List(_) | Type::Slice(_) => {
                        // Lists and slices start with the same (data address, count) pair.
                        self.emit(MirStmt::Copy {
                            dst: out,
                            src: src.project(0, out.ty),
                        });
                    }
                    _ => unreachable!("checked spread source"),
                }
                out
            }
            TypedExprKind::SliceLen { slice } => {
                let out = self.alloc_dst(dst, Type::I27);
                let header = self.lower_expr(slice, None);
                if !self.terminated {
                    self.emit(MirStmt::Copy {
                        dst: out,
                        src: header.project(27, Type::I27),
                    });
                }
                out
            }
            TypedExprKind::ListIndex { .. } | TypedExprKind::SliceIndex { .. } => {
                let src = self.lower_expr_addr_place(expr);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if let Some(d) = dst {
                    if d != src && self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else {
                    src
                }
            }
            TypedExprKind::IntConst(v) => {
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstInt { dst: d, value: *v });
                d
            }
            TypedExprKind::TritConst(v) => {
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstTrit { dst: d, value: *v });
                d
            }
            TypedExprKind::BoolConst(v) => {
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstBool { dst: d, value: *v });
                d
            }
            TypedExprKind::FloatConst(v) => {
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstFloat { dst: d, value: *v });
                d
            }
            TypedExprKind::NullPtr => {
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstInt {
                    dst: d,
                    value: -btvm::core::H,
                });
                d
            }
            TypedExprKind::Var { id, is_global } => {
                let src = self.var_place(*id, *is_global, expr.ty);
                if let Some(d) = dst {
                    if d != src {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else {
                    src
                }
            }
            TypedExprKind::Move { id } => {
                let src = self.var_place(*id, false, expr.ty);
                if let Some(&flag) = self.drop_flags.get(id) {
                    self.emit(MirStmt::ConstBool {
                        dst: flag,
                        value: false,
                    });
                }
                if let Some(d) = dst {
                    if d != src && self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else if self.types.needs_drop(expr.ty) {
                    let tmp = self.new_temp(expr.ty);
                    self.emit(MirStmt::Copy { dst: tmp, src });
                    self.register_temp_drop(tmp, expr.ty);
                    tmp
                } else {
                    src
                }
            }
            TypedExprKind::Deref { ptr } => {
                let raw_ptr = self.lower_expr(ptr, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let ptr_tmp = self.new_temp(ptr.ty);
                self.emit(MirStmt::Copy {
                    dst: ptr_tmp,
                    src: raw_ptr,
                });
                let PlaceRoot::Local(ptr_lid) = ptr_tmp.root else {
                    unreachable!();
                };
                self.addr_taken_temps.insert(ptr_lid);
                let src = Place::indirect_local(ptr_lid, expr.ty);
                if let Some(d) = dst {
                    if self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else {
                    let out = self.new_temp(expr.ty);
                    if self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: out, src });
                    }
                    out
                }
            }
            TypedExprKind::PtrOf { place } => {
                let target_p = self.lower_typed_place(place);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if let PlaceRoot::Local(lid) = target_p.root {
                    if self.temp_locals.contains(&lid) {
                        self.addr_taken_temps.insert(lid);
                    }
                }
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::AddrOf {
                    dst: d,
                    src: target_p,
                });
                d
            }
            TypedExprKind::PtrOffset {
                ptr,
                count,
                elem_width_trits,
            } => {
                let mut p = self.lower_expr(ptr, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if self.expr_may_mutate_place(count, p) {
                    let pinned = self.new_temp(p.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: p,
                    });
                    p = pinned;
                }
                let c = self.lower_expr(count, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::PtrOffset {
                    dst: d,
                    ptr: p,
                    count: c,
                    stride_trits: *elem_width_trits,
                });
                d
            }
            TypedExprKind::PtrAddr { ptr } => {
                let p = self.lower_expr(ptr, dst);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if let Some(d) = dst {
                    if p != d {
                        self.emit(MirStmt::Copy { dst: d, src: p });
                    }
                    d
                } else {
                    p
                }
            }
            TypedExprKind::PtrIsNull { ptr } => {
                let p = self.lower_expr(ptr, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let neg_h = self.new_temp(Type::I27);
                self.emit(MirStmt::ConstInt {
                    dst: neg_h,
                    value: -btvm::core::H,
                });
                let d = self.alloc_dst(dst, Type::Bool);
                self.emit(MirStmt::Binary {
                    dst: d,
                    op: BinaryOp::Eq,
                    lhs: p,
                    rhs: neg_h,
                });
                d
            }
            TypedExprKind::UnsafeBlock { block, val } => {
                self.push_lexical_scope(&block.owned_locals);
                for stmt in &block.stmts {
                    if self.terminated {
                        break;
                    }
                    self.lower_stmt(stmt);
                }
                let out = if let Some(val_expr) = val {
                    let d = self.alloc_dst(dst, expr.ty);
                    if !self.terminated {
                        self.push_temp_scope();
                        let v = self.lower_expr(val_expr, Some(d));
                        if !self.terminated && v != d && self.types.width_trits(expr.ty) > 0 {
                            self.emit(MirStmt::Copy { dst: d, src: v });
                        }
                        self.pop_and_drop_cleanup_frame();
                    }
                    d
                } else {
                    Place::return_slot(Type::Unit)
                };
                self.pop_and_drop_cleanup_frame();
                if !self.terminated && dst.is_none() && need_place {
                    self.register_temp_drop(out, expr.ty);
                }
                out
            }
            TypedExprKind::FieldAccess {
                base, offset_trits, ..
            } => {
                let base_place = if let Some(bp) = self.try_expr_place(base) {
                    bp
                } else {
                    self.lower_expr(base, None)
                };
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let src = base_place.project(i64::from(*offset_trits), expr.ty);
                if let Some(d) = dst {
                    if d != src {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else {
                    src
                }
            }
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
                    if let PlaceRoot::Local(base_lid) = base_p.root {
                        if self.temp_locals.contains(&base_lid) {
                            self.addr_taken_temps.insert(base_lid);
                        }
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
                if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
                    if let Type::Enum(eid) = lhs.ty {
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
            TypedExprKind::IfExpr {
                cond,
                then_block,
                then_val,
                else_block,
                else_val,
            } => {
                let d = self.alloc_dst(dst, expr.ty);
                let c = self.lower_expr(cond, None);
                if self.terminated {
                    return d;
                }
                let then_bb = self.new_block();
                let else_bb = self.new_block();
                let join_bb = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond: c,
                    true_bb: then_bb,
                    false_bb: else_bb,
                });

                let mut any_falls = false;
                for (bb, blk, val_e) in [
                    (then_bb, then_block, then_val),
                    (else_bb, else_block, else_val),
                ] {
                    self.switch_to(bb);
                    self.push_lexical_scope(&blk.owned_locals);
                    for s in &blk.stmts {
                        if self.terminated {
                            break;
                        }
                        self.lower_stmt(s);
                    }
                    if !self.terminated {
                        self.push_temp_scope();
                        let v = self.lower_expr(val_e, Some(d));
                        if !self.terminated && v != d && self.types.width_trits(expr.ty) > 0 {
                            self.emit(MirStmt::Copy { dst: d, src: v });
                        }
                        self.pop_and_drop_cleanup_frame();
                    }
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
                if !self.terminated && dst.is_none() {
                    self.register_temp_drop(d, expr.ty);
                }
                d
            }
            TypedExprKind::MatchExpr {
                scrutinee,
                consumes_scrutinee,
                arms,
            } => {
                let d = self.alloc_dst(dst, expr.ty);
                self.lower_match(scrutinee, *consumes_scrutinee, arms, Some(d));
                if !self.terminated && dst.is_none() {
                    self.register_temp_drop(d, expr.ty);
                }
                d
            }
        }
    }
}
