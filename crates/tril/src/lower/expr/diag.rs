use super::super::*;

impl<'a> LowerCtx<'a> {
    fn emit_stderr_trap(&mut self, msg: Place, trap_code: i64) {
        let sys_buf = self.sys_buf();
        self.emit(MirStmt::StderrWriteAndTrap {
            sys_buf,
            data_addr: msg.project(0, Type::I27),
            len: msg.project(27, Type::I27),
            trap_code,
        });
    }

    fn const_str_temp(&mut self, text: &str) -> Place {
        let p = self.new_temp(Type::String);
        self.emit(MirStmt::ConstString {
            dst: p,
            bytes: text.as_bytes().to_vec(),
        });
        p
    }

    fn append_str(&mut self, acc: Place, part: Place) -> Place {
        let next = self.new_temp(Type::String);
        self.concat_two_strings(acc, part, next);
        self.register_temp_drop(next, Type::String);
        next
    }

    fn call_fmt_fn(&mut self, func: crate::hir::FuncId, val: Place) -> Place {
        let arg = if val.ty.is_composite() {
            CallArg::ByAddr(val)
        } else {
            CallArg::ByValue(val)
        };
        let out = self.new_temp(Type::String);
        self.emit(MirStmt::Call {
            dst: Some(out),
            func,
            args: vec![arg],
        });
        self.register_temp_drop(out, Type::String);
        out
    }

    pub(super) fn lower_diag_expr(&mut self, expr: &TypedExpr, dst: Option<Place>) -> Place {
        match &expr.kind {
            TypedExprKind::Panic { msg, trap_code } => {
                let msg_p = self.lower_expr(msg, None);
                if !self.terminated {
                    self.emit_stderr_trap(msg_p, *trap_code);
                    self.set_term(MirTerm::Return);
                }
                self.alloc_dst(dst, expr.ty)
            }
            TypedExprKind::Assert {
                cond,
                fail_msg,
                trap_code,
            } => {
                self.push_temp_scope();
                let c_raw = self.lower_expr(cond, None);
                let c = self.pin_cond_before_temp_drop(c_raw);
                self.pop_and_drop_cleanup_frame();
                if self.terminated {
                    return Place::return_slot(Type::Unit);
                }
                let ok_bb = self.new_block();
                let fail_bb = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond: c,
                    true_bb: ok_bb,
                    false_bb: fail_bb,
                });
                self.switch_to(fail_bb);
                self.push_temp_scope();
                let msg_p = self.lower_expr(fail_msg, None);
                if !self.terminated {
                    self.emit_stderr_trap(msg_p, *trap_code);
                }
                self.pop_and_drop_cleanup_frame();
                if !self.terminated {
                    self.set_term(MirTerm::Return);
                }
                self.switch_to(ok_bb);
                Place::return_slot(Type::Unit)
            }
            TypedExprKind::AssertEq(spec) => {
                let cleanup_depth = self.cleanup_stack.len();
                self.push_temp_scope();
                let mut l_p = self.lower_expr(&spec.lhs, None);
                if self.terminated {
                    self.pop_and_drop_cleanup_frame();
                    return Place::return_slot(Type::Unit);
                }
                if self.expr_may_mutate_place(&spec.rhs, l_p) && !self.types.is_move(l_p.ty) {
                    let pinned = self.new_temp(l_p.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: l_p,
                    });
                    l_p = pinned;
                }
                let r_p = self.lower_expr(&spec.rhs, None);
                if self.terminated {
                    self.pop_and_drop_cleanup_frame();
                    return Place::return_slot(Type::Unit);
                }
                let cond = self.new_temp(Type::Bool);
                if let Some(cmp_fn) = spec.cmp_func {
                    let call_args = [l_p, r_p]
                        .into_iter()
                        .map(|p| {
                            if p.ty.is_composite() {
                                CallArg::ByAddr(p)
                            } else {
                                CallArg::ByValue(p)
                            }
                        })
                        .collect();
                    self.emit(MirStmt::Call {
                        dst: Some(cond),
                        func: cmp_fn,
                        args: call_args,
                    });
                } else if spec.lhs.ty == Type::String {
                    self.compare_strings(l_p, r_p, cond, false);
                } else {
                    self.emit(MirStmt::Binary {
                        dst: cond,
                        op: BinaryOp::Eq,
                        lhs: l_p,
                        rhs: r_p,
                    });
                }

                let ok_bb = self.new_block();
                let fail_bb = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond,
                    true_bb: ok_bb,
                    false_bb: fail_bb,
                });

                self.switch_to(fail_bb);
                let mut full = self.const_str_temp(&spec.prefix);
                if let Some(extra) = &spec.msg {
                    let extra_p = self.lower_expr(extra, None);
                    if !self.terminated {
                        let sep = self.const_str_temp(": ");
                        full = self.append_str(full, sep);
                        full = self.append_str(full, extra_p);
                    }
                }
                if !self.terminated && (spec.display_func.is_some() || spec.lhs.ty == Type::String)
                {
                    let (ls, rs) = if let Some(fmt_fn) = spec.display_func {
                        (self.call_fmt_fn(fmt_fn, l_p), self.call_fmt_fn(fmt_fn, r_p))
                    } else {
                        (l_p, r_p)
                    };
                    let p_left = self.const_str_temp("\n  left: ");
                    full = self.append_str(full, p_left);
                    full = self.append_str(full, ls);
                    let p_right = self.const_str_temp("\n right: ");
                    full = self.append_str(full, p_right);
                    full = self.append_str(full, rs);
                }
                if !self.terminated {
                    let nl = self.const_str_temp("\n");
                    full = self.append_str(full, nl);
                    self.emit_stderr_trap(full, spec.trap_code);
                }
                self.unwind_cleanups_from(cleanup_depth);
                if !self.terminated {
                    self.set_term(MirTerm::Return);
                }

                self.switch_to(ok_bb);
                self.pop_and_drop_cleanup_frame();
                Place::return_slot(Type::Unit)
            }
            _ => unreachable!("non-diag expr passed to lower_diag_expr"),
        }
    }
}
