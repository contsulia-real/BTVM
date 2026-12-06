//! Lower the three-word string header and byte operations into ordinary MIR.
use super::*;

mod float_fmt;
mod format;

fn addr(s: Place) -> Place {
    s.project(0, Type::I27)
}
fn len(s: Place) -> Place {
    s.project(27, Type::I27)
}
fn cap(s: Place) -> Place {
    s.project(54, Type::I27)
}

impl LowerCtx<'_> {
    pub(in crate::lower) fn word(&mut self, value: i64) -> Place {
        let dst = self.new_temp(Type::I27);
        self.emit(MirStmt::ConstInt { dst, value });
        dst
    }

    pub(in crate::lower) fn binary(
        &mut self,
        op: BinaryOp,
        lhs: Place,
        rhs: Place,
        ty: Type,
    ) -> Place {
        let dst = self.new_temp(ty);
        self.emit(MirStmt::Binary { dst, op, lhs, rhs });
        dst
    }

    fn branch(&mut self, cond: Place, true_bb: BlockId, false_bb: BlockId) {
        self.set_term(MirTerm::BranchBool {
            cond,
            true_bb,
            false_bb,
        });
    }

    pub(in crate::lower) fn sys_buf(&mut self) -> Place {
        let id = self
            .types
            .vecs
            .iter()
            .find(|v| v.elem == Type::I27 && v.len == 5)
            .unwrap()
            .id;
        self.new_temp(Type::Vec(id))
    }

    fn byte_place(&mut self, data_addr: Place, index: Place) -> Place {
        let dst_ptr = self.new_temp(Type::I27);
        self.emit(MirStmt::DynamicIndexAddr {
            dst_ptr,
            data_addr,
            index,
            stride_trits: 9,
        });
        let PlaceRoot::Local(id) = dst_ptr.root else {
            unreachable!()
        };
        Place::indirect_local(id, Type::I9)
    }

    pub(in crate::lower) fn drop_string(&mut self, s: Place) {
        let zero = self.word(0);
        let owned = self.binary(BinaryOp::Gt, cap(s), zero, Type::Bool);
        let unmap = self.new_block();
        let done = self.new_block();
        self.branch(owned, unmap, done);
        self.switch_to(unmap);
        let nine = self.word(9);
        let len_trits = self.binary(BinaryOp::Mul, cap(s), nine, Type::I27);
        let sys_buf = self.sys_buf();
        self.emit(MirStmt::SysMemUnmap {
            sys_buf,
            addr: addr(s),
            len_trits,
        });
        self.set_term(MirTerm::Goto(done));
        self.switch_to(done);
    }

    // Map a fresh buffer or leave an empty header. Trap before exposing a failed mapping.
    pub(in crate::lower) fn alloc_string(&mut self, out: Place, count: Place) {
        let zero = self.word(0);
        let max_count = self.word(btvm::core::H / 9);
        self.emit(MirStmt::ConstString {
            dst: out,
            bytes: Vec::new(),
        });
        let nonempty = self.binary(BinaryOp::Ne, count, zero, Type::Bool);
        let check_positive = self.new_block();
        let check_max = self.new_block();
        let map = self.new_block();
        let ok = self.new_block();
        let failure = self.new_block();
        let done = self.new_block();
        self.branch(nonempty, check_positive, done);
        self.switch_to(check_positive);
        let positive = self.binary(BinaryOp::Gt, count, zero, Type::Bool);
        self.branch(positive, check_max, failure);
        self.switch_to(check_max);
        let not_too_big = self.binary(BinaryOp::Le, count, max_count, Type::Bool);
        self.branch(not_too_big, map, failure);
        self.switch_to(map);
        let nine = self.word(9);
        let len_trits = self.binary(BinaryOp::Mul, count, nine, Type::I27);
        let status = self.new_temp(Type::I27);
        let sys_buf = self.sys_buf();
        self.emit(MirStmt::SysMemMap {
            sys_buf,
            dst_addr: addr(out),
            dst_status: status,
            len_trits,
        });
        let success = self.binary(BinaryOp::Eq, status, zero, Type::Bool);
        self.branch(success, ok, failure);
        self.switch_to(failure);
        self.emit(MirStmt::BoundsCheck {
            index: zero,
            len: 0,
        });
        self.set_term(MirTerm::Goto(done));
        self.switch_to(ok);
        self.emit(MirStmt::Copy {
            dst: len(out),
            src: count,
        });
        self.emit(MirStmt::Copy {
            dst: cap(out),
            src: count,
        });
        self.set_term(MirTerm::Goto(done));
        self.switch_to(done);
    }

    fn copy_bytes(&mut self, dst_addr: Place, src: Place) {
        let nine = self.word(9);
        let len_trits = self.binary(BinaryOp::Mul, len(src), nine, Type::I27);
        self.emit(MirStmt::CopyDynamic {
            dst_addr,
            src_addr: addr(src),
            len_trits,
        });
    }

    fn clone_string(&mut self, src: Place, out: Place) {
        let zero = self.word(0);
        let owned = self.binary(BinaryOp::Gt, cap(src), zero, Type::Bool);
        let deep = self.new_block();
        let shallow = self.new_block();
        let done = self.new_block();
        self.branch(owned, deep, shallow);
        self.switch_to(deep);
        self.alloc_string(out, len(src));
        self.copy_bytes(addr(out), src);
        self.set_term(MirTerm::Goto(done));
        self.switch_to(shallow);
        self.emit(MirStmt::Copy { dst: out, src });
        self.set_term(MirTerm::Goto(done));
        self.switch_to(done);
    }

    pub(in crate::lower) fn compare_strings(
        &mut self,
        a: Place,
        b: Place,
        out: Place,
        invert: bool,
    ) {
        let index = self.word(0);
        let one = self.word(1);
        let lengths_match = self.binary(BinaryOp::Eq, len(a), len(b), Type::Bool);
        let head = self.new_block();
        let check = self.new_block();
        let equal = self.new_block();
        let different = self.new_block();
        let done = self.new_block();
        self.branch(lengths_match, head, different);
        self.switch_to(head);
        let more = self.binary(BinaryOp::Lt, index, len(a), Type::Bool);
        self.branch(more, check, equal);
        self.switch_to(check);
        let lhs = self.byte_place(addr(a), index);
        let rhs = self.byte_place(addr(b), index);
        let matches = self.binary(BinaryOp::Eq, lhs, rhs, Type::Bool);
        self.emit(MirStmt::Binary {
            dst: index,
            op: BinaryOp::Add,
            lhs: index,
            rhs: one,
        });
        self.branch(matches, head, different);
        for (block, value) in [(equal, !invert), (different, invert)] {
            self.switch_to(block);
            self.emit(MirStmt::ConstBool { dst: out, value });
            self.set_term(MirTerm::Goto(done));
        }
        self.switch_to(done);
    }

    fn compare_strings_ord(&mut self, a: Place, b: Place, out: Place) {
        let min_len = self.new_temp(Type::I27);
        let a_shorter = self.binary(BinaryOp::Lt, len(a), len(b), Type::Bool);
        let pick_a = self.new_block();
        let pick_b = self.new_block();
        let start_loop = self.new_block();
        self.branch(a_shorter, pick_a, pick_b);
        self.switch_to(pick_a);
        self.emit(MirStmt::Copy {
            dst: min_len,
            src: len(a),
        });
        self.set_term(MirTerm::Goto(start_loop));
        self.switch_to(pick_b);
        self.emit(MirStmt::Copy {
            dst: min_len,
            src: len(b),
        });
        self.set_term(MirTerm::Goto(start_loop));

        self.switch_to(start_loop);
        let index = self.word(0);
        let one = self.word(1);
        let head = self.new_block();
        let check = self.new_block();
        let ret_cmp_len = self.new_block();
        let ret_neg = self.new_block();
        let ret_pos = self.new_block();
        let done = self.new_block();
        self.set_term(MirTerm::Goto(head));

        self.switch_to(head);
        let more = self.binary(BinaryOp::Lt, index, min_len, Type::Bool);
        self.branch(more, check, ret_cmp_len);

        self.switch_to(check);
        let lhs = self.byte_place(addr(a), index);
        let rhs = self.byte_place(addr(b), index);
        let rel = self.new_temp(Type::Trit);
        self.emit(MirStmt::Cmp3 { dst: rel, lhs, rhs });
        let next_iter = self.new_block();
        self.set_term(MirTerm::BranchTrit {
            scrutinee: rel,
            neg_bb: ret_neg,
            zero_bb: next_iter,
            pos_bb: ret_pos,
        });

        self.switch_to(next_iter);
        self.emit(MirStmt::Binary {
            dst: index,
            op: BinaryOp::Add,
            lhs: index,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(head));

        self.switch_to(ret_cmp_len);
        self.emit(MirStmt::Cmp3 {
            dst: out,
            lhs: len(a),
            rhs: len(b),
        });
        self.set_term(MirTerm::Goto(done));

        for (bb, value) in [(ret_neg, -1i8), (ret_pos, 1i8)] {
            self.switch_to(bb);
            self.emit(MirStmt::ConstTrit { dst: out, value });
            self.set_term(MirTerm::Goto(done));
        }
        self.switch_to(done);
    }

    fn hash_string(&mut self, s: Place, out: Place) {
        const HASH_MOD: i64 = 28_000_000_000;
        let h = self.word(0);
        let index = self.word(0);
        let one = self.word(1);
        let prime = self.word(131);
        let modulus = self.word(HASH_MOD);
        let head = self.new_block();
        let body = self.new_block();
        let done = self.new_block();
        self.set_term(MirTerm::Goto(head));

        self.switch_to(head);
        let more = self.binary(BinaryOp::Lt, index, len(s), Type::Bool);
        self.branch(more, body, done);

        self.switch_to(body);
        let byte_i9 = self.byte_place(addr(s), index);
        let byte = self.coerce_temp(byte_i9, Type::I27);
        let h_mod = self.binary(BinaryOp::Mod, h, modulus, Type::I27);
        let mul = self.binary(BinaryOp::Mul, h_mod, prime, Type::I27);
        self.emit(MirStmt::Binary {
            dst: h,
            op: BinaryOp::Add,
            lhs: mul,
            rhs: byte,
        });
        self.emit(MirStmt::Binary {
            dst: index,
            op: BinaryOp::Add,
            lhs: index,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(head));

        self.switch_to(done);
        let h_mod = self.binary(BinaryOp::Mod, h, modulus, Type::I27);
        let len_mod = self.binary(BinaryOp::Mod, len(s), modulus, Type::I27);
        let mul = self.binary(BinaryOp::Mul, h_mod, prime, Type::I27);
        self.emit(MirStmt::Binary {
            dst: out,
            op: BinaryOp::Add,
            lhs: mul,
            rhs: len_mod,
        });
    }

    pub(in crate::lower) fn lower_raw_hash(
        &mut self,
        inner: &TypedExpr,
        dst: Option<Place>,
    ) -> Place {
        const HASH_MOD: i64 = 28_000_000_000;
        let p = self.lower_expr(inner, None);
        let out = self.alloc_dst(dst, Type::I27);
        if self.terminated {
            return out;
        }
        match inner.ty {
            Type::F27 => {
                self.emit(MirStmt::Copy {
                    dst: out,
                    src: p.project(0, Type::I27),
                });
            }
            Type::F54 => {
                let modulus = self.word(HASH_MOD);
                let prime = self.word(131);
                let lo = self.binary(BinaryOp::Mod, p.project(0, Type::I27), modulus, Type::I27);
                let hi = self.binary(BinaryOp::Mod, p.project(27, Type::I27), modulus, Type::I27);
                let mul = self.binary(BinaryOp::Mul, hi, prime, Type::I27);
                self.emit(MirStmt::Binary {
                    dst: out,
                    op: BinaryOp::Add,
                    lhs: mul,
                    rhs: lo,
                });
            }
            _ => {
                let wide = self.coerce_temp(p, Type::I27);
                self.emit(MirStmt::Copy {
                    dst: out,
                    src: wide,
                });
            }
        }
        out
    }

    pub(in crate::lower) fn concat_two_strings(&mut self, first: Place, second: Place, out: Place) {
        let count = self.binary(BinaryOp::Add, len(first), len(second), Type::I27);
        self.alloc_string(out, count);
        self.copy_bytes(addr(out), first);
        let dst_addr = self.new_temp(Type::I27);
        self.emit(MirStmt::DynamicIndexAddr {
            dst_ptr: dst_addr,
            data_addr: addr(out),
            index: len(first),
            stride_trits: 9,
        });
        self.copy_bytes(dst_addr, second);
    }

    pub(in crate::lower) fn lower_string_op(
        &mut self,
        op: StringOp,
        args: &[TypedExpr],
        dst: Option<Place>,
        ty: Type,
    ) -> Place {
        // Build in a fresh slot: a destination can overlap any input header.
        let out = self.new_temp(ty);
        let mut operands = Vec::with_capacity(args.len());
        for (i, arg) in args.iter().enumerate() {
            let mut value = self.lower_expr(arg, None);
            if self.terminated {
                return out;
            }
            if !args[i + 1..].is_empty() {
                if arg.ty == Type::String {
                    if args[i + 1..]
                        .iter()
                        .any(|e| self.expr_may_mutate_place(e, value))
                    {
                        let snapshot = self.new_temp(Type::String);
                        self.clone_string(value, snapshot);
                        self.register_temp_drop(snapshot, Type::String);
                        value = snapshot;
                    }
                } else {
                    let saved = self.new_temp(arg.ty);
                    self.emit(MirStmt::Copy {
                        dst: saved,
                        src: value,
                    });
                    value = saved;
                }
            }
            operands.push(value);
        }
        let first = operands[0];
        match op {
            StringOp::Len | StringOp::Cap | StringOp::DataAddr => {
                let src = match op {
                    StringOp::Len => len(first),
                    StringOp::Cap => cap(first),
                    _ => addr(first),
                };
                self.emit(MirStmt::Copy { dst: out, src });
            }
            StringOp::IsEmpty => {
                let zero = self.word(0);
                self.emit(MirStmt::Binary {
                    dst: out,
                    op: BinaryOp::Eq,
                    lhs: len(first),
                    rhs: zero,
                });
            }
            StringOp::ByteAt => {
                let index = operands[1];
                self.emit(MirStmt::DynamicBoundsCheck {
                    index,
                    len: len(first),
                });
                let byte = self.byte_place(addr(first), index);
                self.emit(MirStmt::Copy {
                    dst: out,
                    src: byte,
                });
            }
            StringOp::Clone => self.clone_string(first, out),
            StringOp::Concat => self.concat_two_strings(first, operands[1], out),
            StringOp::Eq | StringOp::Ne => {
                self.compare_strings(first, operands[1], out, matches!(op, StringOp::Ne))
            }
            StringOp::Cmp => self.compare_strings_ord(first, operands[1], out),
            StringOp::Hash => self.hash_string(first, out),
            StringOp::FromRawParts => {
                for (dest, src) in [addr(out), len(out), cap(out)].into_iter().zip(operands) {
                    self.emit(MirStmt::Copy { dst: dest, src });
                }
            }
            StringOp::Format => self.format_scalar(first, out),
        }
        if let Some(d) = dst {
            self.emit(MirStmt::Copy { dst: d, src: out });
            d
        } else {
            if ty == Type::String {
                self.register_temp_drop(out, ty);
            }
            out
        }
    }
}
