use super::*;

impl LowerCtx<'_> {
    pub(super) fn emit_reserve_list(
        &mut self,
        list_p: Place,
        lid: ListId,
        min_cap: Place,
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
        let double_check_bb = self.new_block();
        let clamp_max_bb = self.new_block();
        let double_bb = self.new_block();
        let ensure_min_bb = self.new_block();
        let use_min_bb = self.new_block();
        let alloc_bb = self.new_block();
        let map_ok_bb = self.new_block();
        let map_fail_bb = self.new_block();
        let done_bb = self.new_block();

        self.set_term(MirTerm::BranchBool {
            cond: cap_zero,
            true_bb: from_zero_bb,
            false_bb: double_check_bb,
        });

        self.switch_to(from_zero_bb);
        self.emit(MirStmt::Copy {
            dst: new_cap,
            src: min_cap,
        });
        self.set_term(MirTerm::Goto(alloc_bb));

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
        self.set_term(MirTerm::Goto(ensure_min_bb));

        self.switch_to(double_bb);
        let two = self.word(2);
        self.emit(MirStmt::Binary {
            dst: new_cap,
            op: BinaryOp::Mul,
            lhs: cap,
            rhs: two,
        });
        self.set_term(MirTerm::Goto(ensure_min_bb));

        self.switch_to(ensure_min_bb);
        let too_small = self.binary(BinaryOp::Lt, new_cap, min_cap, Type::Bool);
        self.set_term(MirTerm::BranchBool {
            cond: too_small,
            true_bb: use_min_bb,
            false_bb: alloc_bb,
        });

        self.switch_to(use_min_bb);
        self.emit(MirStmt::Copy {
            dst: new_cap,
            src: min_cap,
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
        let finish_bb = self.new_block();
        self.set_term(MirTerm::BranchBool {
            cond: old_has_cap,
            true_bb: unmap_old_bb,
            false_bb: finish_bb,
        });

        self.switch_to(unmap_old_bb);
        let old_trits = self.binary(BinaryOp::Mul, cap, ew, Type::I27);
        let sys_buf2 = self.sys_buf();
        self.emit(MirStmt::SysMemUnmap {
            sys_buf: sys_buf2,
            addr: list_addr(list_p),
            len_trits: old_trits,
        });
        self.set_term(MirTerm::Goto(finish_bb));

        self.switch_to(finish_bb);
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

    fn emit_trap_here(&mut self) {
        let zero = self.word(0);
        self.emit(MirStmt::BoundsCheck {
            index: zero,
            len: 0,
        });
    }

    fn emit_ensure_min_cap(&mut self, list_p: Place, lid: ListId, add_len: Place) {
        let (_, elem_w) = self.list_elem_w(lid);
        let zero = self.word(0);
        let max_cap = self.word(btvm::core::H / elem_w);

        let pos_bb = self.new_block();
        let neg_bb = self.new_block();
        let avail_ok_bb = self.new_block();
        let grow_check_bb = self.new_block();
        let grow_bb = self.new_block();
        let fail_bb = self.new_block();
        let done_bb = self.new_block();

        let is_neg = self.binary(BinaryOp::Lt, add_len, zero, Type::Bool);
        self.set_term(MirTerm::BranchBool {
            cond: is_neg,
            true_bb: neg_bb,
            false_bb: pos_bb,
        });

        self.switch_to(neg_bb);
        self.emit_trap_here();
        self.set_term(MirTerm::Goto(done_bb));

        self.switch_to(pos_bb);
        let is_zero = self.binary(BinaryOp::Eq, add_len, zero, Type::Bool);
        self.set_term(MirTerm::BranchBool {
            cond: is_zero,
            true_bb: done_bb,
            false_bb: avail_ok_bb,
        });

        self.switch_to(avail_ok_bb);
        let avail = self.binary(BinaryOp::Sub, max_cap, list_len(list_p), Type::I27);
        let oom = self.binary(BinaryOp::Gt, add_len, avail, Type::Bool);
        self.set_term(MirTerm::BranchBool {
            cond: oom,
            true_bb: fail_bb,
            false_bb: grow_check_bb,
        });

        self.switch_to(grow_check_bb);
        let min_cap = self.binary(BinaryOp::Add, list_len(list_p), add_len, Type::I27);
        let need_grow = self.binary(BinaryOp::Gt, min_cap, list_cap(list_p), Type::Bool);
        self.set_term(MirTerm::BranchBool {
            cond: need_grow,
            true_bb: grow_bb,
            false_bb: done_bb,
        });

        self.switch_to(grow_bb);
        let err_code = self.word(0);
        let ok = self.emit_reserve_list(list_p, lid, min_cap, err_code);
        self.set_term(MirTerm::BranchBool {
            cond: ok,
            true_bb: done_bb,
            false_bb: fail_bb,
        });

        self.switch_to(fail_bb);
        self.emit_trap_here();
        self.set_term(MirTerm::Goto(done_bb));

        self.switch_to(done_bb);
    }

    pub(super) fn lower_extra_list_op(
        &mut self,
        op: ListOp,
        lid: ListId,
        args: &[TypedExpr],
        dst: Option<Place>,
        expr_ty: Type,
    ) -> Place {
        let (elem_ty, elem_w) = self.list_elem_w(lid);
        match op {
            ListOp::Reserve => {
                let list_p = self.lower_expr_addr_place(&args[0]);
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                let add_p = self.lower_expr(&args[1], None);
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                self.emit_ensure_min_cap(list_p, lid, add_p);
                Place::return_slot(Type::Unit)
            }
            ListOp::Swap => {
                let list_p = self.lower_expr_addr_place(&args[0]);
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                let mut i_p = self.lower_expr(&args[1], None);
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                if self.expr_may_mutate_place(&args[2], i_p) {
                    let pinned = self.new_temp(Type::I27);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: i_p,
                    });
                    i_p = pinned;
                }
                let j_p = self.lower_expr(&args[2], None);
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                self.emit(MirStmt::DynamicBoundsCheck {
                    index: i_p,
                    len: list_len(list_p),
                });
                self.emit(MirStmt::DynamicBoundsCheck {
                    index: j_p,
                    len: list_len(list_p),
                });
                let diff = self.binary(BinaryOp::Ne, i_p, j_p, Type::Bool);
                let swap_bb = self.new_block();
                let done_bb = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond: diff,
                    true_bb: swap_bb,
                    false_bb: done_bb,
                });

                self.switch_to(swap_bb);
                let ptr_i = self.new_temp(Type::I27);
                let PlaceRoot::Local(pi_lid) = ptr_i.root else {
                    unreachable!();
                };
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr: ptr_i,
                    data_addr: list_addr(list_p),
                    index: i_p,
                    stride_trits: elem_w as u32,
                });
                let ptr_j = self.new_temp(Type::I27);
                let PlaceRoot::Local(pj_lid) = ptr_j.root else {
                    unreachable!();
                };
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr: ptr_j,
                    data_addr: list_addr(list_p),
                    index: j_p,
                    stride_trits: elem_w as u32,
                });
                let slot_i = Place::indirect_local(pi_lid, elem_ty);
                let slot_j = Place::indirect_local(pj_lid, elem_ty);
                let tmp = self.new_temp(elem_ty);
                self.emit(MirStmt::Copy {
                    dst: tmp,
                    src: slot_i,
                });
                self.emit(MirStmt::Copy {
                    dst: slot_i,
                    src: slot_j,
                });
                self.emit(MirStmt::Copy {
                    dst: slot_j,
                    src: tmp,
                });
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(done_bb);
                Place::return_slot(Type::Unit)
            }
            ListOp::Insert => {
                let list_p = self.lower_expr_addr_place(&args[0]);
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                let mut idx_p = self.lower_expr(&args[1], None);
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                if self.expr_may_mutate_place(&args[2], idx_p) {
                    let pinned = self.new_temp(Type::I27);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: idx_p,
                    });
                    idx_p = pinned;
                }
                let pg = self.begin_partial_group();
                let item_tmp = self.new_temp(elem_ty);
                let res = self.lower_expr(&args[2], Some(item_tmp));
                if self.terminated {
                    self.disarm_partial_group(pg, false);
                    return Place::return_slot(Type::Unit);
                }
                if res != item_tmp && elem_w > 0 {
                    self.emit(MirStmt::Copy {
                        dst: item_tmp,
                        src: res,
                    });
                }
                self.arm_partial_drop(pg, item_tmp, elem_ty);

                let one = self.word(1);
                let len_p1 = self.binary(BinaryOp::Add, list_len(list_p), one, Type::I27);
                self.emit(MirStmt::DynamicBoundsCheck {
                    index: idx_p,
                    len: len_p1,
                });

                let err_code = self.word(0);
                let need_grow =
                    self.binary(BinaryOp::Ge, list_len(list_p), list_cap(list_p), Type::Bool);
                let grow_bb = self.new_block();
                let fail_bb = self.new_block();
                let shift_init_bb = self.new_block();
                let cond_bb = self.new_block();
                let body_bb = self.new_block();
                let store_bb = self.new_block();
                let done_bb = self.new_block();

                self.set_term(MirTerm::BranchBool {
                    cond: need_grow,
                    true_bb: grow_bb,
                    false_bb: shift_init_bb,
                });

                self.switch_to(grow_bb);
                let grow_ok = self.emit_grow_list(list_p, lid, err_code);
                self.set_term(MirTerm::BranchBool {
                    cond: grow_ok,
                    true_bb: shift_init_bb,
                    false_bb: fail_bb,
                });

                self.switch_to(fail_bb);
                self.emit_trap_here();
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(shift_init_bb);
                let k = self.new_temp(Type::I27);
                self.emit(MirStmt::Binary {
                    dst: k,
                    op: BinaryOp::Sub,
                    lhs: list_len(list_p),
                    rhs: one,
                });
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(cond_bb);
                let cont = self.binary(BinaryOp::Ge, k, idx_p, Type::Bool);
                self.set_term(MirTerm::BranchBool {
                    cond: cont,
                    true_bb: body_bb,
                    false_bb: store_bb,
                });

                self.switch_to(body_bb);
                let k_p1 = self.binary(BinaryOp::Add, k, one, Type::I27);
                let src_ptr = self.new_temp(Type::I27);
                let dst_ptr = self.new_temp(Type::I27);
                let PlaceRoot::Local(sp_lid) = src_ptr.root else {
                    unreachable!();
                };
                let PlaceRoot::Local(dp_lid) = dst_ptr.root else {
                    unreachable!();
                };
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr: src_ptr,
                    data_addr: list_addr(list_p),
                    index: k,
                    stride_trits: elem_w as u32,
                });
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr,
                    data_addr: list_addr(list_p),
                    index: k_p1,
                    stride_trits: elem_w as u32,
                });
                self.emit(MirStmt::Copy {
                    dst: Place::indirect_local(dp_lid, elem_ty),
                    src: Place::indirect_local(sp_lid, elem_ty),
                });
                self.emit(MirStmt::Binary {
                    dst: k,
                    op: BinaryOp::Sub,
                    lhs: k,
                    rhs: one,
                });
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(store_bb);
                let ins_ptr = self.new_temp(Type::I27);
                let PlaceRoot::Local(ip_lid) = ins_ptr.root else {
                    unreachable!();
                };
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr: ins_ptr,
                    data_addr: list_addr(list_p),
                    index: idx_p,
                    stride_trits: elem_w as u32,
                });
                self.emit(MirStmt::Copy {
                    dst: Place::indirect_local(ip_lid, elem_ty),
                    src: item_tmp,
                });
                self.emit(MirStmt::Binary {
                    dst: list_len(list_p),
                    op: BinaryOp::Add,
                    lhs: list_len(list_p),
                    rhs: one,
                });
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(done_bb);
                self.disarm_partial_group(pg, true);
                Place::return_slot(Type::Unit)
            }
            ListOp::Remove => {
                let list_p = self.lower_expr_addr_place(&args[0]);
                let out = self.alloc_dst(dst, expr_ty);
                if self.terminated {
                    return out;
                }
                let idx_p = self.lower_expr(&args[1], None);
                if self.terminated {
                    return out;
                }
                self.emit(MirStmt::DynamicBoundsCheck {
                    index: idx_p,
                    len: list_len(list_p),
                });
                let rm_ptr = self.new_temp(Type::I27);
                let PlaceRoot::Local(rp_lid) = rm_ptr.root else {
                    unreachable!();
                };
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr: rm_ptr,
                    data_addr: list_addr(list_p),
                    index: idx_p,
                    stride_trits: elem_w as u32,
                });
                let rm_tmp = self.new_temp(elem_ty);
                self.emit(MirStmt::Copy {
                    dst: rm_tmp,
                    src: Place::indirect_local(rp_lid, elem_ty),
                });

                let one = self.word(1);
                let last_idx = self.binary(BinaryOp::Sub, list_len(list_p), one, Type::I27);
                let k = self.new_temp(Type::I27);
                self.emit(MirStmt::Copy { dst: k, src: idx_p });

                let cond_bb = self.new_block();
                let body_bb = self.new_block();
                let finish_bb = self.new_block();
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(cond_bb);
                let cont = self.binary(BinaryOp::Lt, k, last_idx, Type::Bool);
                self.set_term(MirTerm::BranchBool {
                    cond: cont,
                    true_bb: body_bb,
                    false_bb: finish_bb,
                });

                self.switch_to(body_bb);
                let k_p1 = self.binary(BinaryOp::Add, k, one, Type::I27);
                let dst_ptr = self.new_temp(Type::I27);
                let src_ptr = self.new_temp(Type::I27);
                let PlaceRoot::Local(dp_lid) = dst_ptr.root else {
                    unreachable!();
                };
                let PlaceRoot::Local(sp_lid) = src_ptr.root else {
                    unreachable!();
                };
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr,
                    data_addr: list_addr(list_p),
                    index: k,
                    stride_trits: elem_w as u32,
                });
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr: src_ptr,
                    data_addr: list_addr(list_p),
                    index: k_p1,
                    stride_trits: elem_w as u32,
                });
                self.emit(MirStmt::Copy {
                    dst: Place::indirect_local(dp_lid, elem_ty),
                    src: Place::indirect_local(sp_lid, elem_ty),
                });
                self.emit(MirStmt::Copy { dst: k, src: k_p1 });
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(finish_bb);
                self.emit(MirStmt::Copy {
                    dst: list_len(list_p),
                    src: last_idx,
                });
                self.emit(MirStmt::Copy {
                    dst: out,
                    src: rm_tmp,
                });
                if dst.is_none() {
                    self.register_temp_drop(out, expr_ty);
                }
                out
            }
            ListOp::Clone => {
                let src_p = self.lower_expr(&args[0], None);
                let out = self.alloc_dst(dst, expr_ty);
                if self.terminated {
                    return out;
                }
                let zero = self.word(0);
                let n = self.new_temp(Type::I27);
                self.emit(MirStmt::Copy {
                    dst: n,
                    src: list_len(src_p),
                });
                let is_empty = self.binary(BinaryOp::Eq, n, zero, Type::Bool);
                let empty_bb = self.new_block();
                let map_bb = self.new_block();
                let fail_bb = self.new_block();
                let ok_bb = self.new_block();
                let done_bb = self.new_block();

                self.set_term(MirTerm::BranchBool {
                    cond: is_empty,
                    true_bb: empty_bb,
                    false_bb: map_bb,
                });

                self.switch_to(empty_bb);
                self.emit_empty_list_header(out);
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(map_bb);
                let ew = self.word(elem_w);
                let len_trits = self.binary(BinaryOp::Mul, n, ew, Type::I27);
                let new_addr = self.new_temp(Type::I27);
                let status = self.new_temp(Type::I27);
                let sys_buf = self.sys_buf();
                self.emit(MirStmt::SysMemMap {
                    sys_buf,
                    dst_addr: new_addr,
                    dst_status: status,
                    len_trits,
                });
                let map_ok = self.binary(BinaryOp::Eq, status, zero, Type::Bool);
                self.set_term(MirTerm::BranchBool {
                    cond: map_ok,
                    true_bb: ok_bb,
                    false_bb: fail_bb,
                });

                self.switch_to(fail_bb);
                self.emit_empty_list_header(out);
                self.emit_trap_here();
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(ok_bb);
                self.emit(MirStmt::CopyDynamic {
                    dst_addr: new_addr,
                    src_addr: list_addr(src_p),
                    len_trits,
                });
                self.emit(MirStmt::Copy {
                    dst: list_addr(out),
                    src: new_addr,
                });
                self.emit(MirStmt::Copy {
                    dst: list_len(out),
                    src: n,
                });
                self.emit(MirStmt::Copy {
                    dst: list_cap(out),
                    src: n,
                });
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(done_bb);
                if dst.is_none() {
                    self.register_temp_drop(out, expr_ty);
                }
                out
            }
            ListOp::ExtendMove => {
                let list_p = self.lower_expr_addr_place(&args[0]);
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                let list_ty = args[0].ty;
                let pg = self.begin_partial_group();
                let other_tmp = self.new_temp(list_ty);
                let res = self.lower_expr(&args[1], Some(other_tmp));
                if self.terminated {
                    self.disarm_partial_group(pg, false);
                    return Place::return_slot(Type::Unit);
                }
                if res != other_tmp {
                    self.emit(MirStmt::Copy {
                        dst: other_tmp,
                        src: res,
                    });
                }
                self.arm_partial_drop(pg, other_tmp, list_ty);

                let zero = self.word(0);
                let n = self.new_temp(Type::I27);
                self.emit(MirStmt::Copy {
                    dst: n,
                    src: list_len(other_tmp),
                });
                let has_elems = self.binary(BinaryOp::Gt, n, zero, Type::Bool);
                let copy_bb = self.new_block();
                let done_bb = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond: has_elems,
                    true_bb: copy_bb,
                    false_bb: done_bb,
                });

                self.switch_to(copy_bb);
                self.emit_ensure_min_cap(list_p, lid, n);
                let dst_ptr = self.new_temp(Type::I27);
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr,
                    data_addr: list_addr(list_p),
                    index: list_len(list_p),
                    stride_trits: elem_w as u32,
                });
                let ew = self.word(elem_w);
                let copy_trits = self.binary(BinaryOp::Mul, n, ew, Type::I27);
                self.emit(MirStmt::CopyDynamic {
                    dst_addr: dst_ptr,
                    src_addr: list_addr(other_tmp),
                    len_trits: copy_trits,
                });
                self.emit(MirStmt::Binary {
                    dst: list_len(list_p),
                    op: BinaryOp::Add,
                    lhs: list_len(list_p),
                    rhs: n,
                });
                self.emit(MirStmt::Copy {
                    dst: list_len(other_tmp),
                    src: zero,
                });
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(done_bb);
                self.emit_drop_place(other_tmp, list_ty);
                self.disarm_partial_group(pg, true);
                Place::return_slot(Type::Unit)
            }
            ListOp::ExtendCopy => {
                let list_p = self.lower_expr_addr_place(&args[0]);
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                let other_p = self.lower_expr(&args[1], None);
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                let zero = self.word(0);
                let n = self.new_temp(Type::I27);
                self.emit(MirStmt::Copy {
                    dst: n,
                    src: list_len(other_p),
                });
                let has_elems = self.binary(BinaryOp::Gt, n, zero, Type::Bool);
                let copy_bb = self.new_block();
                let done_bb = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond: has_elems,
                    true_bb: copy_bb,
                    false_bb: done_bb,
                });

                self.switch_to(copy_bb);
                self.emit_ensure_min_cap(list_p, lid, n);
                let dst_ptr = self.new_temp(Type::I27);
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr,
                    data_addr: list_addr(list_p),
                    index: list_len(list_p),
                    stride_trits: elem_w as u32,
                });
                let ew = self.word(elem_w);
                let copy_trits = self.binary(BinaryOp::Mul, n, ew, Type::I27);
                self.emit(MirStmt::CopyDynamic {
                    dst_addr: dst_ptr,
                    src_addr: list_addr(other_p),
                    len_trits: copy_trits,
                });
                self.emit(MirStmt::Binary {
                    dst: list_len(list_p),
                    op: BinaryOp::Add,
                    lhs: list_len(list_p),
                    rhs: n,
                });
                self.set_term(MirTerm::Goto(done_bb));

                self.switch_to(done_bb);
                Place::return_slot(Type::Unit)
            }
            _ => unreachable!("unexpected ListOp in lower_extra_list_op"),
        }
    }
}
