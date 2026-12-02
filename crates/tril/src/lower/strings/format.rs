use super::super::*;
use super::addr;

impl LowerCtx<'_> {
    pub(super) fn format_scalar(&mut self, value: Place, out: Place) {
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

    pub(super) fn format_integer(&mut self, value: Place, out: Place) {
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

    pub(super) fn decimal_width(&mut self, magnitude: Place) -> Place {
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
    pub(super) fn write_decimal_digits(&mut self, magnitude: Place, out: Place, end: Place) {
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
    pub(super) fn write_decimal(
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

    pub(super) fn float_const(&mut self, literal: &str) -> Place {
        let dst = self.new_temp(Type::F54);
        let value =
            crate::btf_lit::parse_decimal_btf(literal, false, btvm::btf::FloatFormat::Float54)
                .expect("valid decimal constant");
        self.emit(MirStmt::ConstFloat { dst, value });
        dst
    }

    pub(super) fn read_byte_i27(&mut self, s: Place, index: Place) -> Place {
        let byte = self.byte_place(addr(s), index);
        let out = self.new_temp(Type::I27);
        self.emit(MirStmt::WidenInt {
            dst: out,
            src: byte,
        });
        out
    }

    pub(super) fn write_byte_i27(&mut self, s: Place, index: Place, ch: Place) {
        let byte = self.byte_place(addr(s), index);
        self.emit(MirStmt::NarrowInt { dst: byte, src: ch });
    }

    pub(super) fn write_byte_lit(&mut self, s: Place, index: Place, ascii: i64) {
        let byte = self.byte_place(addr(s), index);
        self.emit(MirStmt::ConstInt {
            dst: byte,
            value: ascii,
        });
    }

    // Writes exactly 9 decimal digits of `val` into `out[end_idx - 9 .. end_idx]`.
    pub(super) fn write_fixed_9_digits(&mut self, out: Place, end_idx: i64, value: Place) {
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
    pub(super) fn copy_scratch_slice(
        &mut self,
        out: Place,
        pos: Place,
        src_start: Place,
        count: Place,
    ) {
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
}
