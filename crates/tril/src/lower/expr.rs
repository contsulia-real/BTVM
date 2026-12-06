//! Submodule extracted from parent module.

use super::*;

mod composites;
mod diag;
mod ops_calls;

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
            TypedExprKind::RawHash(inner) => self.lower_raw_hash(inner, dst),
            TypedExprKind::Panic { .. }
            | TypedExprKind::Assert { .. }
            | TypedExprKind::AssertEq(_) => self.lower_diag_expr(expr, dst),
            TypedExprKind::ListOp { op, list_id, args } => {
                self.lower_list_op(*op, *list_id, args, dst, expr.ty)
            }
            TypedExprKind::RangeOp {
                op,
                inclusive,
                args,
            } => {
                let r_p = self.lower_expr(&args[0], None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let start = r_p.project(0, Type::I27);
                let end = r_p.project(27, Type::I27);
                let out = self.alloc_dst(dst, expr.ty);
                match op {
                    RangeOp::Contains => {
                        let x_p = self.lower_expr(&args[1], None);
                        if self.terminated {
                            return out;
                        }
                        let ge = self.binary(BinaryOp::Ge, x_p, start, Type::Bool);
                        let check_upper = self.new_block();
                        let fail_bb = self.new_block();
                        let done_bb = self.new_block();
                        self.set_term(MirTerm::BranchBool {
                            cond: ge,
                            true_bb: check_upper,
                            false_bb: fail_bb,
                        });
                        self.switch_to(fail_bb);
                        self.emit(MirStmt::ConstBool {
                            dst: out,
                            value: false,
                        });
                        self.set_term(MirTerm::Goto(done_bb));
                        self.switch_to(check_upper);
                        let upper = self.binary(
                            if *inclusive {
                                BinaryOp::Le
                            } else {
                                BinaryOp::Lt
                            },
                            x_p,
                            end,
                            Type::Bool,
                        );
                        self.emit(MirStmt::Copy {
                            dst: out,
                            src: upper,
                        });
                        self.set_term(MirTerm::Goto(done_bb));
                        self.switch_to(done_bb);
                        out
                    }
                    RangeOp::IsEmpty => {
                        let cmp_op = if *inclusive {
                            BinaryOp::Gt
                        } else {
                            BinaryOp::Ge
                        };
                        let empty = self.binary(cmp_op, start, end, Type::Bool);
                        self.emit(MirStmt::Copy {
                            dst: out,
                            src: empty,
                        });
                        out
                    }
                    RangeOp::Len => {
                        let cmp_op = if *inclusive {
                            BinaryOp::Gt
                        } else {
                            BinaryOp::Ge
                        };
                        let empty = self.binary(cmp_op, start, end, Type::Bool);
                        let empty_bb = self.new_block();
                        let non_empty_bb = self.new_block();
                        let join_bb = self.new_block();
                        self.set_term(MirTerm::BranchBool {
                            cond: empty,
                            true_bb: empty_bb,
                            false_bb: non_empty_bb,
                        });
                        self.switch_to(empty_bb);
                        self.emit(MirStmt::ConstInt { dst: out, value: 0 });
                        self.set_term(MirTerm::Goto(join_bb));
                        self.switch_to(non_empty_bb);
                        let diff = self.binary(BinaryOp::Sub, end, start, Type::I27);
                        if *inclusive {
                            let one = self.word(1);
                            let plus1 = self.binary(BinaryOp::Add, diff, one, Type::I27);
                            self.emit(MirStmt::Copy {
                                dst: out,
                                src: plus1,
                            });
                        } else {
                            self.emit(MirStmt::Copy {
                                dst: out,
                                src: diff,
                            });
                        }
                        self.set_term(MirTerm::Goto(join_bb));
                        self.switch_to(join_bb);
                        out
                    }
                }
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
                if let PlaceRoot::Local(lid) = target_p.root
                    && self.temp_locals.contains(&lid)
                {
                    self.addr_taken_temps.insert(lid);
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
            TypedExprKind::StructLit { .. }
            | TypedExprKind::EnumConstruct { .. }
            | TypedExprKind::VecLit { .. }
            | TypedExprKind::VecRepeat { .. }
            | TypedExprKind::Index { .. }
            | TypedExprKind::VecSum { .. }
            | TypedExprKind::VecLen { .. }
            | TypedExprKind::VecDot { .. }
            | TypedExprKind::VecTDot { .. }
            | TypedExprKind::VecSelect3 { .. } => self.lower_composite_expr(expr, dst),
            TypedExprKind::Cmp3 { .. }
            | TypedExprKind::Unary { .. }
            | TypedExprKind::Binary { .. }
            | TypedExprKind::Cast { .. }
            | TypedExprKind::MakeIfaceView { .. }
            | TypedExprKind::IfaceCall { .. }
            | TypedExprKind::MakeClosure { .. }
            | TypedExprKind::ClosureCall { .. }
            | TypedExprKind::Call { .. } => self.lower_ops_call_expr(expr, dst),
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
