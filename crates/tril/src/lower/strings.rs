//! Lower the three-word string header and byte operations into ordinary MIR.
use super::*;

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
    pub(super) fn word(&mut self, value: i64) -> Place {
        let dst = self.new_temp(Type::I27);
        self.emit(MirStmt::ConstInt { dst, value });
        dst
    }

    pub(super) fn binary(&mut self, op: BinaryOp, lhs: Place, rhs: Place, ty: Type) -> Place {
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

    pub(super) fn sys_buf(&mut self) -> Place {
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

    pub(super) fn drop_string(&mut self, s: Place) {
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
    pub(super) fn alloc_string(&mut self, out: Place, count: Place) {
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

    fn compare_strings(&mut self, a: Place, b: Place, out: Place, invert: bool) {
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

    pub(super) fn lower_string_op(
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
            StringOp::Concat => {
                let second = operands[1];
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
            StringOp::Eq | StringOp::Ne => {
                self.compare_strings(first, operands[1], out, matches!(op, StringOp::Ne))
            }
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

    fn format_scalar(&mut self, value: Place, out: Place) {
        if value.ty.is_float() {
            self.format_float(value, out);
            return;
        }
        if matches!(value.ty, Type::Bool | Type::Trit) {
            let neg = self.new_block();
            let zero = self.new_block();
            let done = self.new_block();
            let mut literals: Vec<(BlockId, &[u8])> = Vec::new();
            if value.ty == Type::Bool {
                self.branch(value, neg, zero);
                literals.extend([(neg, &b"true"[..]), (zero, &b"false"[..])]);
            } else {
                let pos = self.new_block();
                self.set_term(MirTerm::BranchTrit {
                    scrutinee: value,
                    neg_bb: neg,
                    zero_bb: zero,
                    pos_bb: pos,
                });
                literals.extend([(neg, &b"0t-"[..]), (zero, &b"0t0"[..]), (pos, &b"0t+"[..])]);
            }
            for (block, literal) in literals {
                self.switch_to(block);
                self.emit(MirStmt::ConstString {
                    dst: out,
                    bytes: literal.to_vec(),
                });
                self.set_term(MirTerm::Goto(done));
            }
            self.switch_to(done);
            return;
        }

        self.format_integer(value, out);
    }

    fn format_integer(&mut self, value: Place, out: Place) {
        let signed = self.coerce_temp(value, Type::I27);
        let zero = self.word(0);
        let negative = self.binary(BinaryOp::Lt, signed, zero, Type::Bool);
        let magnitude = self.new_temp(Type::I27);
        self.emit(MirStmt::Copy {
            dst: magnitude,
            src: signed,
        });
        let negate = self.new_block();
        let measure = self.new_block();
        self.branch(negative, negate, measure);
        self.switch_to(negate);
        self.emit(MirStmt::Binary {
            dst: magnitude,
            op: BinaryOp::Sub,
            lhs: zero,
            rhs: signed,
        });
        self.set_term(MirTerm::Goto(measure));
        self.switch_to(measure);
        self.write_decimal(magnitude, negative, out, None);
    }

    fn decimal_width(&mut self, magnitude: Place) -> Place {
        let zero = self.word(0);
        let one = self.word(1);
        let ten = self.word(10);
        let count = self.word(0);
        let remaining = self.new_temp(Type::I27);
        self.emit(MirStmt::Copy {
            dst: remaining,
            src: magnitude,
        });
        let count_loop = self.new_block();
        let done = self.new_block();
        self.set_term(MirTerm::Goto(count_loop));
        self.switch_to(count_loop);
        self.emit(MirStmt::Binary {
            dst: count,
            op: BinaryOp::Add,
            lhs: count,
            rhs: one,
        });
        self.emit(MirStmt::Binary {
            dst: remaining,
            op: BinaryOp::Div,
            lhs: remaining,
            rhs: ten,
        });
        let more = self.binary(BinaryOp::Ne, remaining, zero, Type::Bool);
        self.branch(more, count_loop, done);
        self.switch_to(done);
        count
    }

    // Writes backwards from end, consuming the magnitude temp.
    fn write_decimal_digits(&mut self, magnitude: Place, out: Place, end: Place) {
        let zero = self.word(0);
        let one = self.word(1);
        let ten = self.word(10);
        let ascii_zero = self.word(48);
        let count = self.new_temp(Type::I27);
        self.emit(MirStmt::Copy {
            dst: count,
            src: end,
        });
        let digits = self.new_block();
        let done = self.new_block();
        self.set_term(MirTerm::Goto(digits));
        self.switch_to(digits);
        self.emit(MirStmt::Binary {
            dst: count,
            op: BinaryOp::Sub,
            lhs: count,
            rhs: one,
        });
        let digit = self.binary(BinaryOp::Mod, magnitude, ten, Type::I27);
        let ascii = self.binary(BinaryOp::Add, digit, ascii_zero, Type::I27);
        let byte = self.byte_place(addr(out), count);
        self.emit(MirStmt::NarrowInt {
            dst: byte,
            src: ascii,
        });
        self.emit(MirStmt::Binary {
            dst: magnitude,
            op: BinaryOp::Div,
            lhs: magnitude,
            rhs: ten,
        });
        let more = self.binary(BinaryOp::Ne, magnitude, zero, Type::Bool);
        self.branch(more, digits, done);
        self.switch_to(done);
    }

    // Returns the start of the reserved suffix after the sign and digits.
    fn write_decimal(
        &mut self,
        magnitude: Place,
        negative: Place,
        out: Place,
        suffix: Option<Place>,
    ) -> Place {
        let end = self.decimal_width(magnitude);
        let sign = self.new_block();
        let allocate = self.new_block();
        self.branch(negative, sign, allocate);
        self.switch_to(sign);
        let one = self.word(1);
        self.emit(MirStmt::Binary {
            dst: end,
            op: BinaryOp::Add,
            lhs: end,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(allocate));
        self.switch_to(allocate);
        let capacity = suffix.map_or(end, |extra| {
            self.binary(BinaryOp::Add, end, extra, Type::I27)
        });
        self.alloc_string(out, capacity);
        let sign = self.new_block();
        let digits = self.new_block();
        self.branch(negative, sign, digits);
        self.switch_to(sign);
        let zero = self.word(0);
        let first = self.byte_place(addr(out), zero);
        self.emit(MirStmt::ConstInt {
            dst: first,
            value: 45,
        });
        self.set_term(MirTerm::Goto(digits));
        self.switch_to(digits);
        self.write_decimal_digits(magnitude, out, end);
        end
    }

    fn float_const(&mut self, literal: &str) -> Place {
        let dst = self.new_temp(Type::F54);
        let value =
            crate::btf_lit::parse_decimal_btf(literal, false, btvm::btf::FloatFormat::Float54)
                .expect("valid decimal constant");
        self.emit(MirStmt::ConstFloat { dst, value });
        dst
    }

    fn read_byte_i27(&mut self, s: Place, index: Place) -> Place {
        let byte = self.byte_place(addr(s), index);
        let out = self.new_temp(Type::I27);
        self.emit(MirStmt::WidenInt {
            dst: out,
            src: byte,
        });
        out
    }

    fn write_byte_i27(&mut self, s: Place, index: Place, ch: Place) {
        let byte = self.byte_place(addr(s), index);
        self.emit(MirStmt::NarrowInt { dst: byte, src: ch });
    }

    fn write_byte_lit(&mut self, s: Place, index: Place, ascii: i64) {
        let byte = self.byte_place(addr(s), index);
        self.emit(MirStmt::ConstInt {
            dst: byte,
            value: ascii,
        });
    }

    // Writes exactly 9 decimal digits of `val` into `out[end_idx - 9 .. end_idx]`.
    fn write_fixed_9_digits(&mut self, out: Place, end_idx: i64, value: Place) {
        let zero = self.word(0);
        let one = self.word(1);
        let ten = self.word(10);
        let ascii_zero = self.word(48);
        let remaining = self.new_temp(Type::I27);
        self.emit(MirStmt::Copy {
            dst: remaining,
            src: value,
        });
        let idx = self.word(end_idx);
        let count = self.word(9);
        let check = self.new_block();
        let body = self.new_block();
        let done = self.new_block();
        self.set_term(MirTerm::Goto(check));
        self.switch_to(check);
        let more = self.binary(BinaryOp::Gt, count, zero, Type::Bool);
        self.branch(more, body, done);
        self.switch_to(body);
        self.emit(MirStmt::Binary {
            dst: idx,
            op: BinaryOp::Sub,
            lhs: idx,
            rhs: one,
        });
        let digit = self.binary(BinaryOp::Mod, remaining, ten, Type::I27);
        let ascii = self.binary(BinaryOp::Add, digit, ascii_zero, Type::I27);
        self.write_byte_i27(out, idx, ascii);
        self.emit(MirStmt::Binary {
            dst: remaining,
            op: BinaryOp::Div,
            lhs: remaining,
            rhs: ten,
        });
        self.emit(MirStmt::Binary {
            dst: count,
            op: BinaryOp::Sub,
            lhs: count,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(check));
        self.switch_to(done);
    }

    // Copies `count` bytes starting at `out[src_start..]` into `out[pos..]`, advancing `pos`.
    fn copy_scratch_slice(&mut self, out: Place, pos: Place, src_start: Place, count: Place) {
        let one = self.word(1);
        let k = self.word(0);
        let check = self.new_block();
        let body = self.new_block();
        let done = self.new_block();
        self.set_term(MirTerm::Goto(check));
        self.switch_to(check);
        let more = self.binary(BinaryOp::Lt, k, count, Type::Bool);
        self.branch(more, body, done);
        self.switch_to(body);
        let src_idx = self.binary(BinaryOp::Add, src_start, k, Type::I27);
        let ch = self.read_byte_i27(out, src_idx);
        self.write_byte_i27(out, pos, ch);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        self.emit(MirStmt::Binary {
            dst: k,
            op: BinaryOp::Add,
            lhs: k,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(check));
        self.switch_to(done);
    }

    fn format_float(&mut self, value: Place, out: Place) {
        let is_f27 = value.ty == Type::F27;
        let x = self.coerce_temp(value, Type::F54);
        let zero = self.word(0);
        let one = self.word(1);
        let float_zero = self.coerce_temp(zero, Type::F54);
        let negative = self.binary(BinaryOp::Lt, x, float_zero, Type::Bool);
        let done = self.new_block();
        let nan = self.new_block();
        let classify_inf = self.new_block();
        let infinite = self.new_block();
        let neg_inf = self.new_block();
        let pos_inf = self.new_block();
        let check_zero = self.new_block();
        let is_zero_bb = self.new_block();
        let finite = self.new_block();

        let unordered = self.binary(BinaryOp::Ne, x, x, Type::Bool);
        self.branch(unordered, nan, classify_inf);
        self.switch_to(classify_inf);
        let diff = self.binary(BinaryOp::Sub, x, x, Type::F54);
        let is_inf = self.binary(BinaryOp::Ne, diff, float_zero, Type::Bool);
        self.branch(is_inf, infinite, check_zero);
        self.switch_to(infinite);
        self.branch(negative, neg_inf, pos_inf);
        self.switch_to(check_zero);
        let is_zero = self.binary(BinaryOp::Eq, x, float_zero, Type::Bool);
        self.branch(is_zero, is_zero_bb, finite);

        for (block, literal) in [
            (nan, &b"NaN"[..]),
            (neg_inf, b"-inf"),
            (pos_inf, b"inf"),
            (is_zero_bb, b"0.0"),
        ] {
            self.switch_to(block);
            self.emit(MirStmt::ConstString {
                dst: out,
                bytes: literal.to_vec(),
            });
            self.set_term(MirTerm::Goto(done));
        }

        self.switch_to(finite);
        let mag = self.new_temp(Type::F54);
        self.emit(MirStmt::Copy { dst: mag, src: x });
        let negate = self.new_block();
        let normalize_start = self.new_block();
        self.branch(negative, negate, normalize_start);
        self.switch_to(negate);
        self.emit(MirStmt::Binary {
            dst: mag,
            op: BinaryOp::Sub,
            lhs: float_zero,
            rhs: x,
        });
        self.set_term(MirTerm::Goto(normalize_start));

        // Normalize non-zero finite `mag` into `[1.0, 10.0)` and track base-10 exponent `exp`.
        self.switch_to(normalize_start);
        let exp = self.word(0);
        let f_ten = self.float_const("10");
        let f_one = self.float_const("1.0");
        let scale_down = self.new_block();
        let check_up = self.new_block();
        let scale_up = self.new_block();
        let post_scale = self.new_block();
        let need_down = self.binary(BinaryOp::Ge, mag, f_ten, Type::Bool);
        self.branch(need_down, scale_down, check_up);

        self.switch_to(scale_down);
        for (literal, step) in [("1e1000", 1000), ("1e100", 100), ("1e10", 10), ("10", 1)] {
            let factor = self.float_const(literal);
            let step_val = self.word(step);
            let check = self.new_block();
            let divide = self.new_block();
            let next = self.new_block();
            self.set_term(MirTerm::Goto(check));
            self.switch_to(check);
            let large = self.binary(BinaryOp::Ge, mag, factor, Type::Bool);
            self.branch(large, divide, next);
            self.switch_to(divide);
            self.emit(MirStmt::Binary {
                dst: mag,
                op: BinaryOp::Div,
                lhs: mag,
                rhs: factor,
            });
            self.emit(MirStmt::Binary {
                dst: exp,
                op: BinaryOp::Add,
                lhs: exp,
                rhs: step_val,
            });
            self.set_term(MirTerm::Goto(check));
            self.switch_to(next);
        }
        self.set_term(MirTerm::Goto(post_scale));

        self.switch_to(check_up);
        let need_up = self.binary(BinaryOp::Lt, mag, f_one, Type::Bool);
        self.branch(need_up, scale_up, post_scale);

        self.switch_to(scale_up);
        for (thresh_lit, factor_lit, step) in [
            ("1e-1000", "1e1000", 1000),
            ("1e-100", "1e100", 100),
            ("1e-10", "1e10", 10),
            ("1.0", "10", 1),
        ] {
            let thresh = self.float_const(thresh_lit);
            let factor = self.float_const(factor_lit);
            let step_val = self.word(step);
            let check = self.new_block();
            let mul = self.new_block();
            let next = self.new_block();
            self.set_term(MirTerm::Goto(check));
            self.switch_to(check);
            let small = self.binary(BinaryOp::Lt, mag, thresh, Type::Bool);
            self.branch(small, mul, next);
            self.switch_to(mul);
            self.emit(MirStmt::Binary {
                dst: mag,
                op: BinaryOp::Mul,
                lhs: mag,
                rhs: factor,
            });
            self.emit(MirStmt::Binary {
                dst: exp,
                op: BinaryOp::Sub,
                lhs: exp,
                rhs: step_val,
            });
            self.set_term(MirTerm::Goto(check));
            self.switch_to(next);
        }
        self.set_term(MirTerm::Goto(post_scale));

        // Guard against scaling `0.999... * 10.0` rounding up to `10.0`.
        self.switch_to(post_scale);
        let overshoot = self.binary(BinaryOp::Ge, mag, f_ten, Type::Bool);
        let fix_overshoot = self.new_block();
        let extract = self.new_block();
        self.branch(overshoot, fix_overshoot, extract);
        self.switch_to(fix_overshoot);
        self.emit(MirStmt::Binary {
            dst: mag,
            op: BinaryOp::Div,
            lhs: mag,
            rhs: f_ten,
        });
        self.emit(MirStmt::Binary {
            dst: exp,
            op: BinaryOp::Add,
            lhs: exp,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(extract));

        // Extract 9 significant digits (f27) or 18 significant digits split into hi+lo (f54).
        self.switch_to(extract);
        let sig_max = if is_f27 { 9 } else { 18 };
        let hi = self.new_temp(Type::I27);
        let lo = self.word(0);
        let billion = self.word(1_000_000_000);
        let two = self.word(2);
        if is_f27 {
            let f_scale2 = self.float_const("2e8");
            let scaled2 = self.binary(BinaryOp::Mul, mag, f_scale2, Type::F54);
            let truncated = self.new_temp(Type::I27);
            self.emit(MirStmt::FloatToInt {
                dst: truncated,
                src: scaled2,
            });
            let rounded = self.binary(BinaryOp::Add, truncated, one, Type::I27);
            self.emit(MirStmt::Binary {
                dst: hi,
                op: BinaryOp::Div,
                lhs: rounded,
                rhs: two,
            });
        } else {
            let f_scale_hi = self.float_const("1e8");
            let scaled_hi = self.binary(BinaryOp::Mul, mag, f_scale_hi, Type::F54);
            self.emit(MirStmt::FloatToInt {
                dst: hi,
                src: scaled_hi,
            });
            let hi_float = self.coerce_temp(hi, Type::F54);
            let rem = self.binary(BinaryOp::Sub, scaled_hi, hi_float, Type::F54);
            let f_scale_lo2 = self.float_const("2e9");
            let scaled_lo2 = self.binary(BinaryOp::Mul, rem, f_scale_lo2, Type::F54);
            let t_lo = self.new_temp(Type::I27);
            self.emit(MirStmt::FloatToInt {
                dst: t_lo,
                src: scaled_lo2,
            });
            let lo_rounded = self.binary(BinaryOp::Add, t_lo, one, Type::I27);
            let lo_val = self.binary(BinaryOp::Div, lo_rounded, two, Type::I27);
            let lo_carry = self.binary(BinaryOp::Div, lo_val, billion, Type::I27);
            self.emit(MirStmt::Binary {
                dst: lo,
                op: BinaryOp::Mod,
                lhs: lo_val,
                rhs: billion,
            });
            self.emit(MirStmt::Binary {
                dst: hi,
                op: BinaryOp::Add,
                lhs: hi,
                rhs: lo_carry,
            });
        }

        let hi_overflow = self.binary(BinaryOp::Ge, hi, billion, Type::Bool);
        let handle_carry = self.new_block();
        let build_digits = self.new_block();
        self.branch(hi_overflow, handle_carry, build_digits);
        self.switch_to(handle_carry);
        let hundred_m = self.word(100_000_000);
        self.emit(MirStmt::Copy {
            dst: hi,
            src: hundred_m,
        });
        self.emit(MirStmt::Copy { dst: lo, src: zero });
        self.emit(MirStmt::Binary {
            dst: exp,
            op: BinaryOp::Add,
            lhs: exp,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(build_digits));

        // Allocate `50` bytes: `out[0..26]` holds final text, `out[32..50]` holds scratch ASCII digits.
        self.switch_to(build_digits);
        let cap_50 = self.word(50);
        self.alloc_string(out, cap_50);
        self.write_fixed_9_digits(out, 41, hi);
        if !is_f27 {
            self.write_fixed_9_digits(out, 50, lo);
        }

        // Trim trailing `'0'` digits down to at least 1 digit.
        let scratch_base = self.word(32);
        let sig_len = self.word(sig_max);
        let ascii_zero = self.word(48);
        let trim_check = self.new_block();
        let trim_char = self.new_block();
        let trim_step = self.new_block();
        let render = self.new_block();
        self.set_term(MirTerm::Goto(trim_check));
        self.switch_to(trim_check);
        let gt_one = self.binary(BinaryOp::Gt, sig_len, one, Type::Bool);
        self.branch(gt_one, trim_char, render);
        self.switch_to(trim_char);
        let last_off = self.binary(BinaryOp::Sub, sig_len, one, Type::I27);
        let last_idx = self.binary(BinaryOp::Add, scratch_base, last_off, Type::I27);
        let last_ch = self.read_byte_i27(out, last_idx);
        let is_zero_ch = self.binary(BinaryOp::Eq, last_ch, ascii_zero, Type::Bool);
        self.branch(is_zero_ch, trim_step, render);
        self.switch_to(trim_step);
        self.emit(MirStmt::Binary {
            dst: sig_len,
            op: BinaryOp::Sub,
            lhs: sig_len,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(trim_check));

        // Choose fixed-point (`-4 <= exp < 12`) vs scientific (`exp < -4 || exp >= 12`).
        self.switch_to(render);
        let pos = self.word(0);
        let write_neg = self.new_block();
        let choose_fmt = self.new_block();
        self.branch(negative, write_neg, choose_fmt);
        self.switch_to(write_neg);
        self.write_byte_lit(out, pos, 45);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(choose_fmt));

        self.switch_to(choose_fmt);
        let min_fixed_exp = self.word(-4);
        let max_fixed_exp = self.word(12);
        let sci_small = self.binary(BinaryOp::Lt, exp, min_fixed_exp, Type::Bool);
        let check_large_exp = self.new_block();
        let sci_bb = self.new_block();
        let fixed_bb = self.new_block();
        let finish_len = self.new_block();
        self.branch(sci_small, sci_bb, check_large_exp);
        self.switch_to(check_large_exp);
        let sci_large = self.binary(BinaryOp::Ge, exp, max_fixed_exp, Type::Bool);
        self.branch(sci_large, sci_bb, fixed_bb);

        // Scientific notation: `d.<frac>e[-]<exp>`
        self.switch_to(sci_bb);
        let first_ch = self.read_byte_i27(out, scratch_base);
        self.write_byte_i27(out, pos, first_ch);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        self.write_byte_lit(out, pos, 46);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        let sci_single = self.binary(BinaryOp::Eq, sig_len, one, Type::Bool);
        let sci_zero_frac = self.new_block();
        let sci_copy_frac = self.new_block();
        let sci_exp = self.new_block();
        self.branch(sci_single, sci_zero_frac, sci_copy_frac);
        self.switch_to(sci_zero_frac);
        self.write_byte_lit(out, pos, 48);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(sci_exp));
        self.switch_to(sci_copy_frac);
        let frac_start = self.word(33);
        let frac_count = self.binary(BinaryOp::Sub, sig_len, one, Type::I27);
        self.copy_scratch_slice(out, pos, frac_start, frac_count);
        self.set_term(MirTerm::Goto(sci_exp));

        self.switch_to(sci_exp);
        self.write_byte_lit(out, pos, i64::from(b'e'));
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        let abs_exp = self.new_temp(Type::I27);
        self.emit(MirStmt::Copy {
            dst: abs_exp,
            src: exp,
        });
        let exp_neg = self.binary(BinaryOp::Lt, exp, zero, Type::Bool);
        let sci_exp_neg = self.new_block();
        let sci_exp_digits = self.new_block();
        self.branch(exp_neg, sci_exp_neg, sci_exp_digits);
        self.switch_to(sci_exp_neg);
        self.write_byte_lit(out, pos, 45);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        self.emit(MirStmt::Binary {
            dst: abs_exp,
            op: BinaryOp::Sub,
            lhs: zero,
            rhs: exp,
        });
        self.set_term(MirTerm::Goto(sci_exp_digits));
        self.switch_to(sci_exp_digits);
        let exp_w = self.decimal_width(abs_exp);
        let end_exp = self.binary(BinaryOp::Add, pos, exp_w, Type::I27);
        self.write_decimal_digits(abs_exp, out, end_exp);
        self.emit(MirStmt::Copy {
            dst: pos,
            src: end_exp,
        });
        self.set_term(MirTerm::Goto(finish_len));

        // Fixed-point formatting for `-4 <= exp < 12`.
        self.switch_to(fixed_bb);
        let fixed_neg = self.binary(BinaryOp::Lt, exp, zero, Type::Bool);
        let small_fixed = self.new_block();
        let normal_fixed = self.new_block();
        self.branch(fixed_neg, small_fixed, normal_fixed);

        // `exp` in `-4..-1`: `0.` + `(-1 - exp)` `'0'`s + `sig_len` digits.
        self.switch_to(small_fixed);
        self.write_byte_lit(out, pos, 48);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        self.write_byte_lit(out, pos, 46);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        let neg_one = self.word(-1);
        let zeros = self.binary(BinaryOp::Sub, neg_one, exp, Type::I27);
        let z_check = self.new_block();
        let z_body = self.new_block();
        let z_done = self.new_block();
        self.set_term(MirTerm::Goto(z_check));
        self.switch_to(z_check);
        let z_more = self.binary(BinaryOp::Gt, zeros, zero, Type::Bool);
        self.branch(z_more, z_body, z_done);
        self.switch_to(z_body);
        self.write_byte_lit(out, pos, 48);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        self.emit(MirStmt::Binary {
            dst: zeros,
            op: BinaryOp::Sub,
            lhs: zeros,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(z_check));
        self.switch_to(z_done);
        self.copy_scratch_slice(out, pos, scratch_base, sig_len);
        self.set_term(MirTerm::Goto(finish_len));

        // `exp` in `0..11`: emit `exp + 1` integer digits, `.`, then trailing digits or `0`.
        self.switch_to(normal_fixed);
        let int_digits = self.binary(BinaryOp::Add, exp, one, Type::I27);
        let k = self.word(0);
        let int_check = self.new_block();
        let int_body = self.new_block();
        let int_from_scratch = self.new_block();
        let int_pad_zero = self.new_block();
        let int_step = self.new_block();
        let fixed_dot = self.new_block();
        self.set_term(MirTerm::Goto(int_check));
        self.switch_to(int_check);
        let int_more = self.binary(BinaryOp::Lt, k, int_digits, Type::Bool);
        self.branch(int_more, int_body, fixed_dot);
        self.switch_to(int_body);
        let has_sig = self.binary(BinaryOp::Lt, k, sig_len, Type::Bool);
        self.branch(has_sig, int_from_scratch, int_pad_zero);
        self.switch_to(int_from_scratch);
        let src_idx = self.binary(BinaryOp::Add, scratch_base, k, Type::I27);
        let dig = self.read_byte_i27(out, src_idx);
        self.write_byte_i27(out, pos, dig);
        self.set_term(MirTerm::Goto(int_step));
        self.switch_to(int_pad_zero);
        self.write_byte_lit(out, pos, 48);
        self.set_term(MirTerm::Goto(int_step));
        self.switch_to(int_step);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        self.emit(MirStmt::Binary {
            dst: k,
            op: BinaryOp::Add,
            lhs: k,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(int_check));

        self.switch_to(fixed_dot);
        self.write_byte_lit(out, pos, 46);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        let has_frac = self.binary(BinaryOp::Lt, k, sig_len, Type::Bool);
        let fixed_frac_copy = self.new_block();
        let fixed_frac_zero = self.new_block();
        self.branch(has_frac, fixed_frac_copy, fixed_frac_zero);
        self.switch_to(fixed_frac_copy);
        let rem_start = self.binary(BinaryOp::Add, scratch_base, k, Type::I27);
        let rem_count = self.binary(BinaryOp::Sub, sig_len, k, Type::I27);
        self.copy_scratch_slice(out, pos, rem_start, rem_count);
        self.set_term(MirTerm::Goto(finish_len));
        self.switch_to(fixed_frac_zero);
        self.write_byte_lit(out, pos, 48);
        self.emit(MirStmt::Binary {
            dst: pos,
            op: BinaryOp::Add,
            lhs: pos,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(finish_len));

        self.switch_to(finish_len);
        self.emit(MirStmt::Copy {
            dst: len(out),
            src: pos,
        });
        self.set_term(MirTerm::Goto(done));
        self.switch_to(done);
    }
}
