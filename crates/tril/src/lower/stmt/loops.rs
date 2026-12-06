use super::*;

impl<'a> LowerCtx<'a> {
    pub(super) fn lower_tuple_destruct(&mut self, init: &TypedExpr, bindings: &[Option<VarId>]) {
        let tmp = self.lower_owned_replacement(init);
        if self.terminated {
            return;
        }
        let Type::Struct(sid) = init.ty else {
            unreachable!("checked tuple destructuring");
        };
        let fields: Vec<(u32, Type)> = self.types.structs[sid.0]
            .fields
            .iter()
            .map(|f| (f.offset_trits, f.ty))
            .collect();
        for ((off, fty), binding) in fields.into_iter().zip(bindings.iter()) {
            let src = tmp.project(i64::from(off), fty);
            if let Some(vid) = binding {
                let dst = self.var_place(*vid, false, fty);
                self.emit(MirStmt::Copy { dst, src });
                if let Some(&flag) = self.drop_flags.get(vid) {
                    self.emit(MirStmt::ConstBool {
                        dst: flag,
                        value: true,
                    });
                }
            } else if self.types.needs_drop(fty) {
                self.emit_drop_place(src, fty);
            }
        }
    }

    pub(super) fn lower_for_stmt(
        &mut self,
        var_id: VarId,
        iter: &TypedExpr,
        tuple_bindings: &[(u32, VarId)],
        body: &TypedBlock,
    ) {
        self.push_temp_scope();
        let iter_p = self.lower_expr(iter, None);
        if self.terminated {
            self.pop_and_drop_cleanup_frame();
            return;
        }
        if let Some(inclusive) = self.types.is_range_type(iter.ty) {
            self.lower_range_for(var_id, iter_p, inclusive, body);
            self.pop_and_drop_cleanup_frame();
            return;
        }

        if let PlaceRoot::Local(lid) = iter_p.root
            && self.temp_locals.contains(&lid)
        {
            self.addr_taken_temps.insert(lid);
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
        let ptr_lid = self.borrowed_ptr_locals[&var_id];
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
        for &(off_trits, bvid) in tuple_bindings {
            let b_ptr_lid = self.borrowed_ptr_locals[&bvid];
            let b_ptr_place = Place::local(b_ptr_lid, Type::I27);
            if off_trits == 0 {
                self.emit(MirStmt::Copy {
                    dst: b_ptr_place,
                    src: ptr_place,
                });
            } else {
                let off_p = self.word(i64::from(off_trits));
                self.emit(MirStmt::Binary {
                    dst: b_ptr_place,
                    op: BinaryOp::Add,
                    lhs: ptr_place,
                    rhs: off_p,
                });
            }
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

    fn lower_range_for(
        &mut self,
        var_id: VarId,
        iter_p: Place,
        inclusive: bool,
        body: &TypedBlock,
    ) {
        let cur_p = self.new_temp(Type::I27);
        self.emit(MirStmt::Copy {
            dst: cur_p,
            src: iter_p.project(0, Type::I27),
        });
        let end_p = self.new_temp(Type::I27);
        self.emit(MirStmt::Copy {
            dst: end_p,
            src: iter_p.project(27, Type::I27),
        });
        let one = self.word(1);
        let var_p = self.var_place(var_id, false, Type::I27);

        let cond_bb = self.new_block();
        let body_bb = self.new_block();
        let step_bb = self.new_block();
        let exit_bb = self.new_block();
        self.set_term(MirTerm::Goto(cond_bb));

        self.switch_to(cond_bb);
        let cond_op = if inclusive {
            BinaryOp::Le
        } else {
            BinaryOp::Lt
        };
        let cond_p = self.binary(cond_op, cur_p, end_p, Type::Bool);
        self.set_term(MirTerm::BranchBool {
            cond: cond_p,
            true_bb: body_bb,
            false_bb: exit_bb,
        });

        self.switch_to(body_bb);
        self.emit(MirStmt::Copy {
            dst: var_p,
            src: cur_p,
        });
        let loop_depth = self.cleanup_stack.len();
        self.loop_stack.push((step_bb, exit_bb, loop_depth));
        self.lower_block(body);
        if !self.terminated {
            self.set_term(MirTerm::Goto(step_bb));
        }
        self.loop_stack.pop();

        self.switch_to(step_bb);
        if inclusive {
            // Avoid overflow when `end == I27_MAX` by stopping before incrementing.
            let at_end = self.binary(BinaryOp::Eq, cur_p, end_p, Type::Bool);
            let inc_bb = self.new_block();
            self.set_term(MirTerm::BranchBool {
                cond: at_end,
                true_bb: exit_bb,
                false_bb: inc_bb,
            });
            self.switch_to(inc_bb);
            self.emit(MirStmt::Binary {
                dst: cur_p,
                op: BinaryOp::Add,
                lhs: cur_p,
                rhs: one,
            });
            self.set_term(MirTerm::Goto(body_bb));
        } else {
            self.emit(MirStmt::Binary {
                dst: cur_p,
                op: BinaryOp::Add,
                lhs: cur_p,
                rhs: one,
            });
            self.set_term(MirTerm::Goto(cond_bb));
        }

        self.switch_to(exit_bb);
    }
}
