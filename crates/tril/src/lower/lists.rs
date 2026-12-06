//! Lower the three-word dynamic `list<T>` header and operations into TCIM-MIR (§3.2, §7).

use super::*;
use crate::types::ListId;

mod ops;

pub(super) fn list_addr(l: Place) -> Place {
    l.project(0, Type::I27)
}
pub(super) fn list_len(l: Place) -> Place {
    l.project(27, Type::I27)
}
pub(super) fn list_cap(l: Place) -> Place {
    l.project(54, Type::I27)
}

impl LowerCtx<'_> {
    pub(super) fn list_elem_w(&self, lid: ListId) -> (Type, i64) {
        let ldef = &self.types.lists[lid.0];
        (ldef.elem, i64::from(ldef.elem_width_trits))
    }

    pub(super) fn emit_empty_list_header(&mut self, dst: Place) {
        self.emit(MirStmt::ConstInt {
            dst: list_addr(dst),
            value: -btvm::core::H,
        });
        self.emit(MirStmt::ConstInt {
            dst: list_len(dst),
            value: 0,
        });
        self.emit(MirStmt::ConstInt {
            dst: list_cap(dst),
            value: 0,
        });
    }

    fn emit_result_err(&mut self, out: Place, res_ty: Type, err_code: Place) {
        let err_ty = Type::Struct(self.types.error_struct);
        self.emit(MirStmt::ConstTrit {
            dst: out.project(0, Type::Trit),
            value: 0,
        });
        self.emit(MirStmt::Copy {
            dst: out.project(1, err_ty),
            src: err_code,
        });
        let ok_w = self.types.width_trits(res_ty);
        if ok_w > 28 {
            self.emit(MirStmt::ZeroRange {
                dst: out,
                offset_trits: 28,
                len_trits: ok_w - 28,
            });
        }
    }

    pub(super) fn drop_list(&mut self, list_p: Place, lid: ListId) {
        let (elem_ty, elem_w) = self.list_elem_w(lid);
        let zero = self.word(0);
        let one = self.word(1);

        if self.types.needs_drop(elem_ty) {
            let idx = self.new_temp(Type::I27);
            self.emit(MirStmt::Binary {
                dst: idx,
                op: BinaryOp::Sub,
                lhs: list_len(list_p),
                rhs: one,
            });
            let cond_bb = self.new_block();
            let body_bb = self.new_block();
            let after_elems = self.new_block();
            self.set_term(MirTerm::Goto(cond_bb));

            self.switch_to(cond_bb);
            let cont = self.binary(BinaryOp::Ge, idx, zero, Type::Bool);
            self.set_term(MirTerm::BranchBool {
                cond: cont,
                true_bb: body_bb,
                false_bb: after_elems,
            });

            self.switch_to(body_bb);
            let elem_ptr = self.new_temp(Type::I27);
            let PlaceRoot::Local(ptr_lid) = elem_ptr.root else {
                unreachable!();
            };
            self.emit(MirStmt::DynamicIndexAddr {
                dst_ptr: elem_ptr,
                data_addr: list_addr(list_p),
                index: idx,
                stride_trits: elem_w as u32,
            });
            self.emit_drop_place(Place::indirect_local(ptr_lid, elem_ty), elem_ty);
            self.emit(MirStmt::Binary {
                dst: idx,
                op: BinaryOp::Sub,
                lhs: idx,
                rhs: one,
            });
            self.set_term(MirTerm::Goto(cond_bb));
            self.switch_to(after_elems);
        }

        let has_cap = self.binary(BinaryOp::Gt, list_cap(list_p), zero, Type::Bool);
        let unmap_bb = self.new_block();
        let done_bb = self.new_block();
        self.set_term(MirTerm::BranchBool {
            cond: has_cap,
            true_bb: unmap_bb,
            false_bb: done_bb,
        });
        self.switch_to(unmap_bb);
        let ew = self.word(elem_w);
        let len_trits = self.binary(BinaryOp::Mul, list_cap(list_p), ew, Type::I27);
        let sys_buf = self.sys_buf();
        self.emit(MirStmt::SysMemUnmap {
            sys_buf,
            addr: list_addr(list_p),
            len_trits,
        });
        self.set_term(MirTerm::Goto(done_bb));
        self.switch_to(done_bb);
    }

    pub(super) fn emit_grow_list(
        &mut self,
        list_p: Place,
        lid: ListId,
        err_code_out: Place,
    ) -> Place {
        let (_, elem_w) = self.list_elem_w(lid);
        let zero = self.word(0);
        let max_cap_val = btvm::core::H / elem_w;
        let max_cap = self.word(max_cap_val);
        let ok = self.new_temp(Type::Bool);
        self.emit(MirStmt::ConstBool {
            dst: ok,
            value: false,
        });

        let cap = self.new_temp(Type::I27);
        self.emit(MirStmt::Copy {
            dst: cap,
            src: list_cap(list_p),
        });
        let new_cap = self.new_temp(Type::I27);

        let cap_zero = self.binary(BinaryOp::Eq, cap, zero, Type::Bool);
        let from_zero_bb = self.new_block();
        let check_at_max_bb = self.new_block();
        let at_max_fail_bb = self.new_block();
        let double_check_bb = self.new_block();
        let clamp_max_bb = self.new_block();
        let double_bb = self.new_block();
        let alloc_bb = self.new_block();
        let map_ok_bb = self.new_block();
        let map_fail_bb = self.new_block();
        let done_bb = self.new_block();

        self.set_term(MirTerm::BranchBool {
            cond: cap_zero,
            true_bb: from_zero_bb,
            false_bb: check_at_max_bb,
        });

        self.switch_to(from_zero_bb);
        let init_cap = 4_i64.min(max_cap_val);
        if init_cap == 0 {
            self.emit(MirStmt::ConstInt {
                dst: err_code_out,
                value: -8,
            });
            self.set_term(MirTerm::Goto(done_bb));
        } else {
            self.emit(MirStmt::ConstInt {
                dst: new_cap,
                value: init_cap,
            });
            self.set_term(MirTerm::Goto(alloc_bb));
        }

        self.switch_to(check_at_max_bb);
        let at_max = self.binary(BinaryOp::Ge, cap, max_cap, Type::Bool);
        self.set_term(MirTerm::BranchBool {
            cond: at_max,
            true_bb: at_max_fail_bb,
            false_bb: double_check_bb,
        });

        self.switch_to(at_max_fail_bb);
        self.emit(MirStmt::ConstInt {
            dst: err_code_out,
            value: -8,
        });
        self.set_term(MirTerm::Goto(done_bb));

        self.switch_to(double_check_bb);
        let half_max = self.word(max_cap_val / 2);
        let will_exceed = self.binary(BinaryOp::Gt, cap, half_max, Type::Bool);
        self.set_term(MirTerm::BranchBool {
            cond: will_exceed,
            true_bb: clamp_max_bb,
            false_bb: double_bb,
        });

        self.switch_to(clamp_max_bb);
        self.emit(MirStmt::Copy {
            dst: new_cap,
            src: max_cap,
        });
        self.set_term(MirTerm::Goto(alloc_bb));

        self.switch_to(double_bb);
        let two = self.word(2);
        self.emit(MirStmt::Binary {
            dst: new_cap,
            op: BinaryOp::Mul,
            lhs: cap,
            rhs: two,
        });
        self.set_term(MirTerm::Goto(alloc_bb));

        self.switch_to(alloc_bb);
        let ew = self.word(elem_w);
        let new_trits = self.binary(BinaryOp::Mul, new_cap, ew, Type::I27);
        let new_addr = self.new_temp(Type::I27);
        let status = self.new_temp(Type::I27);
        let sys_buf = self.sys_buf();
        self.emit(MirStmt::SysMemMap {
            sys_buf,
            dst_addr: new_addr,
            dst_status: status,
            len_trits: new_trits,
        });
        let map_ok = self.binary(BinaryOp::Eq, status, zero, Type::Bool);
        self.set_term(MirTerm::BranchBool {
            cond: map_ok,
            true_bb: map_ok_bb,
            false_bb: map_fail_bb,
        });

        self.switch_to(map_fail_bb);
        self.emit(MirStmt::Copy {
            dst: err_code_out,
            src: status,
        });
        self.set_term(MirTerm::Goto(done_bb));

        self.switch_to(map_ok_bb);
        let len_trits = self.binary(BinaryOp::Mul, list_len(list_p), ew, Type::I27);
        self.emit(MirStmt::CopyDynamic {
            dst_addr: new_addr,
            src_addr: list_addr(list_p),
            len_trits,
        });
        let old_has_cap = self.binary(BinaryOp::Gt, cap, zero, Type::Bool);
        let unmap_old_bb = self.new_block();
        let finish_grow_bb = self.new_block();
        self.set_term(MirTerm::BranchBool {
            cond: old_has_cap,
            true_bb: unmap_old_bb,
            false_bb: finish_grow_bb,
        });
        self.switch_to(unmap_old_bb);
        let old_trits = self.binary(BinaryOp::Mul, cap, ew, Type::I27);
        let sys_buf2 = self.sys_buf();
        self.emit(MirStmt::SysMemUnmap {
            sys_buf: sys_buf2,
            addr: list_addr(list_p),
            len_trits: old_trits,
        });
        self.set_term(MirTerm::Goto(finish_grow_bb));

        self.switch_to(finish_grow_bb);
        self.emit(MirStmt::Copy {
            dst: list_addr(list_p),
            src: new_addr,
        });
        self.emit(MirStmt::Copy {
            dst: list_cap(list_p),
            src: new_cap,
        });
        self.emit(MirStmt::ConstBool {
            dst: ok,
            value: true,
        });
        self.set_term(MirTerm::Goto(done_bb));

        self.switch_to(done_bb);
        ok
    }

    pub(super) fn lower_list_op(
        &mut self,
        op: ListOp,
        lid: ListId,
        args: &[TypedExpr],
        dst: Option<Place>,
        expr_ty: Type,
    ) -> Place {
        let (elem_ty, elem_w) = self.list_elem_w(lid);
        match op {
            ListOp::New => {
                let out = self.alloc_dst(dst, expr_ty);
                self.emit_empty_list_header(out);
                if dst.is_none() {
                    self.register_temp_drop(out, expr_ty);
                }
                out
            }
            ListOp::WithCapacity => {
                let cap_req = self.lower_expr(&args[0], None);
                let out = self.alloc_dst(dst, expr_ty);
                if self.terminated {
                    return out;
                }
                let zero = self.word(0);
                let max_cap = self.word(btvm::core::H / elem_w);

                let bad_bb = self.new_block();
                let check_zero_bb = self.new_block();
                let empty_bb = self.new_block();
                let check_max_bb = self.new_block();
                let oom_bb = self.new_block();
                let map_bb = self.new_block();
                let ok_bb = self.new_block();
                let map_fail_bb = self.new_block();
                let done_bb = self.new_block();

                let is_neg = self.binary(BinaryOp::Lt, cap_req, zero, Type::Bool);
                self.set_term(MirTerm::BranchBool {
                    cond: is_neg,
                    true_bb: bad_bb,
                    false_bb: check_zero_bb,
                });

                self.switch_to(bad_bb);
                let einval = self.word(-2);
                self.emit_result_err(out, expr_ty, einval);
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(check_zero_bb);
                let is_zero = self.binary(BinaryOp::Eq, cap_req, zero, Type::Bool);
                self.set_term(MirTerm::BranchBool {
                    cond: is_zero,
                    true_bb: empty_bb,
                    false_bb: check_max_bb,
                });

                self.switch_to(empty_bb);
                self.emit(MirStmt::ConstTrit {
                    dst: out.project(0, Type::Trit),
                    value: -1,
                });
                self.emit_empty_list_header(out.project(1, Type::List(lid)));
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(check_max_bb);
                let over = self.binary(BinaryOp::Gt, cap_req, max_cap, Type::Bool);
                self.set_term(MirTerm::BranchBool {
                    cond: over,
                    true_bb: oom_bb,
                    false_bb: map_bb,
                });

                self.switch_to(oom_bb);
                let enomem = self.word(-8);
                self.emit_result_err(out, expr_ty, enomem);
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(map_bb);
                let ew = self.word(elem_w);
                let len_trits = self.binary(BinaryOp::Mul, cap_req, ew, Type::I27);
                let mapped = self.new_temp(Type::I27);
                let status = self.new_temp(Type::I27);
                let sys_buf = self.sys_buf();
                self.emit(MirStmt::SysMemMap {
                    sys_buf,
                    dst_addr: mapped,
                    dst_status: status,
                    len_trits,
                });
                let map_ok = self.binary(BinaryOp::Eq, status, zero, Type::Bool);
                self.set_term(MirTerm::BranchBool {
                    cond: map_ok,
                    true_bb: ok_bb,
                    false_bb: map_fail_bb,
                });

                self.switch_to(map_fail_bb);
                self.emit_result_err(out, expr_ty, status);
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(ok_bb);
                self.emit(MirStmt::ConstTrit {
                    dst: out.project(0, Type::Trit),
                    value: -1,
                });
                let ok_list = out.project(1, Type::List(lid));
                self.emit(MirStmt::Copy {
                    dst: list_addr(ok_list),
                    src: mapped,
                });
                self.emit(MirStmt::Copy {
                    dst: list_len(ok_list),
                    src: zero,
                });
                self.emit(MirStmt::Copy {
                    dst: list_cap(ok_list),
                    src: cap_req,
                });
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(done_bb);
                if dst.is_none() {
                    self.register_temp_drop(out, expr_ty);
                }
                out
            }
            ListOp::Len | ListOp::Cap | ListOp::DataAddr => {
                let list_p = self.lower_expr(&args[0], None);
                let out = self.alloc_dst(dst, expr_ty);
                if self.terminated {
                    return out;
                }
                let src = match op {
                    ListOp::Len => list_len(list_p),
                    ListOp::Cap => list_cap(list_p),
                    _ => list_addr(list_p),
                };
                self.emit(MirStmt::Copy { dst: out, src });
                out
            }
            ListOp::IsEmpty => {
                let list_p = self.lower_expr(&args[0], None);
                let out = self.alloc_dst(dst, expr_ty);
                if self.terminated {
                    return out;
                }
                let zero = self.word(0);
                self.emit(MirStmt::Binary {
                    dst: out,
                    op: BinaryOp::Eq,
                    lhs: list_len(list_p),
                    rhs: zero,
                });
                out
            }
            ListOp::Sum => {
                let list_p = self.lower_expr(&args[0], None);
                let out = self.alloc_dst(dst, expr_ty);
                if self.terminated {
                    return out;
                }
                self.emit(MirStmt::ListSum {
                    dst: out,
                    data_addr: list_addr(list_p),
                    len: list_len(list_p),
                    elem_ty,
                });
                out
            }
            ListOp::Clear => {
                let list_p = self.lower_expr_addr_place(&args[0]);
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                let zero = self.word(0);
                let one = self.word(1);
                if self.types.needs_drop(elem_ty) {
                    let idx = self.new_temp(Type::I27);
                    self.emit(MirStmt::Binary {
                        dst: idx,
                        op: BinaryOp::Sub,
                        lhs: list_len(list_p),
                        rhs: one,
                    });
                    let cond_bb = self.new_block();
                    let body_bb = self.new_block();
                    let done_bb = self.new_block();
                    self.set_term(MirTerm::Goto(cond_bb));
                    self.switch_to(cond_bb);
                    let cont = self.binary(BinaryOp::Ge, idx, zero, Type::Bool);
                    self.set_term(MirTerm::BranchBool {
                        cond: cont,
                        true_bb: body_bb,
                        false_bb: done_bb,
                    });
                    self.switch_to(body_bb);
                    let elem_ptr = self.new_temp(Type::I27);
                    let PlaceRoot::Local(ptr_lid) = elem_ptr.root else {
                        unreachable!();
                    };
                    self.emit(MirStmt::DynamicIndexAddr {
                        dst_ptr: elem_ptr,
                        data_addr: list_addr(list_p),
                        index: idx,
                        stride_trits: elem_w as u32,
                    });
                    self.emit_drop_place(Place::indirect_local(ptr_lid, elem_ty), elem_ty);
                    self.emit(MirStmt::Binary {
                        dst: idx,
                        op: BinaryOp::Sub,
                        lhs: idx,
                        rhs: one,
                    });
                    self.set_term(MirTerm::Goto(cond_bb));
                    self.switch_to(done_bb);
                }
                self.emit(MirStmt::Copy {
                    dst: list_len(list_p),
                    src: zero,
                });
                Place::return_slot(Type::Unit)
            }
            ListOp::Pop => {
                let list_p = self.lower_expr_addr_place(&args[0]);
                let out = self.alloc_dst(dst, expr_ty);
                if self.terminated {
                    return out;
                }
                let zero = self.word(0);
                let one = self.word(1);
                let empty_bb = self.new_block();
                let pop_bb = self.new_block();
                let done_bb = self.new_block();

                let is_empty = self.binary(BinaryOp::Eq, list_len(list_p), zero, Type::Bool);
                self.set_term(MirTerm::BranchBool {
                    cond: is_empty,
                    true_bb: empty_bb,
                    false_bb: pop_bb,
                });

                self.switch_to(empty_bb);
                let einval = self.word(-2);
                self.emit_result_err(out, expr_ty, einval);
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(pop_bb);
                let new_len = self.binary(BinaryOp::Sub, list_len(list_p), one, Type::I27);
                self.emit(MirStmt::Copy {
                    dst: list_len(list_p),
                    src: new_len,
                });
                let elem_ptr = self.new_temp(Type::I27);
                let PlaceRoot::Local(ptr_lid) = elem_ptr.root else {
                    unreachable!();
                };
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr: elem_ptr,
                    data_addr: list_addr(list_p),
                    index: new_len,
                    stride_trits: elem_w as u32,
                });
                self.emit(MirStmt::ConstTrit {
                    dst: out.project(0, Type::Trit),
                    value: -1,
                });
                self.emit(MirStmt::Copy {
                    dst: out.project(1, elem_ty),
                    src: Place::indirect_local(ptr_lid, elem_ty),
                });
                let total_w = self.types.width_trits(expr_ty);
                let tail = total_w - 1 - (elem_w as u32);
                if tail > 0 {
                    self.emit(MirStmt::ZeroRange {
                        dst: out,
                        offset_trits: 1 + elem_w,
                        len_trits: tail,
                    });
                }
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(done_bb);
                if dst.is_none() {
                    self.register_temp_drop(out, expr_ty);
                }
                out
            }
            ListOp::Push | ListOp::TryPush => {
                let list_p = self.lower_expr_addr_place(&args[0]);
                if self.terminated {
                    return self.alloc_dst(dst, expr_ty);
                }
                let pg = self.begin_partial_group();
                let item_tmp = self.new_temp(elem_ty);
                let res = self.lower_expr(&args[1], Some(item_tmp));
                if self.terminated {
                    self.disarm_partial_group(pg, false);
                    return self.alloc_dst(dst, expr_ty);
                }
                if res != item_tmp && elem_w > 0 {
                    self.emit(MirStmt::Copy {
                        dst: item_tmp,
                        src: res,
                    });
                }
                self.arm_partial_drop(pg, item_tmp, elem_ty);

                let out = if op == ListOp::TryPush {
                    self.alloc_dst(dst, expr_ty)
                } else {
                    Place::return_slot(Type::Unit)
                };

                let zero = self.word(0);
                let one = self.word(1);
                let err_code = self.word(0);
                let need_grow =
                    self.binary(BinaryOp::Ge, list_len(list_p), list_cap(list_p), Type::Bool);
                let grow_bb = self.new_block();
                let store_bb = self.new_block();
                let fail_bb = self.new_block();
                let done_bb = self.new_block();

                self.set_term(MirTerm::BranchBool {
                    cond: need_grow,
                    true_bb: grow_bb,
                    false_bb: store_bb,
                });

                self.switch_to(grow_bb);
                let grow_ok = self.emit_grow_list(list_p, lid, err_code);
                self.set_term(MirTerm::BranchBool {
                    cond: grow_ok,
                    true_bb: store_bb,
                    false_bb: fail_bb,
                });

                self.switch_to(fail_bb);
                if op == ListOp::Push {
                    self.emit(MirStmt::BoundsCheck {
                        index: zero,
                        len: 0,
                    });
                    self.set_term(MirTerm::Goto(done_bb));
                } else {
                    self.emit_drop_place(item_tmp, elem_ty);
                    self.emit_result_err(out, expr_ty, err_code);
                    self.set_term(MirTerm::Goto(done_bb));
                }

                self.switch_to(store_bb);
                let elem_ptr = self.new_temp(Type::I27);
                let PlaceRoot::Local(ptr_lid) = elem_ptr.root else {
                    unreachable!();
                };
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr: elem_ptr,
                    data_addr: list_addr(list_p),
                    index: list_len(list_p),
                    stride_trits: elem_w as u32,
                });
                self.emit(MirStmt::Copy {
                    dst: Place::indirect_local(ptr_lid, elem_ty),
                    src: item_tmp,
                });
                self.emit(MirStmt::Binary {
                    dst: list_len(list_p),
                    op: BinaryOp::Add,
                    lhs: list_len(list_p),
                    rhs: one,
                });
                if op == ListOp::TryPush {
                    self.emit(MirStmt::ConstTrit {
                        dst: out.project(0, Type::Trit),
                        value: -1,
                    });
                    let total_w = self.types.width_trits(expr_ty);
                    if total_w > 1 {
                        self.emit(MirStmt::ZeroRange {
                            dst: out,
                            offset_trits: 1,
                            len_trits: total_w - 1,
                        });
                    }
                }
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(done_bb);
                self.disarm_partial_group(pg, true);
                if op == ListOp::TryPush && dst.is_none() {
                    self.register_temp_drop(out, expr_ty);
                }
                out
            }
            ListOp::Insert
            | ListOp::Remove
            | ListOp::Swap
            | ListOp::Reserve
            | ListOp::Clone
            | ListOp::ExtendMove
            | ListOp::ExtendCopy => self.lower_extra_list_op(op, lid, args, dst, expr_ty),
        }
    }
}
