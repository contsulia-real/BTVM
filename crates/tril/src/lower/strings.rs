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

    fn format_float(&mut self, value: Place, out: Place) {
        let x = self.coerce_temp(value, Type::F54);
        let zero = self.word(0);
        let float_zero = self.coerce_temp(zero, Type::F54);
        let negative = self.binary(BinaryOp::Lt, x, float_zero, Type::Bool);
        let done = self.new_block();
        let nan = self.new_block();
        let classify = self.new_block();
        let infinite = self.new_block();
        let finite = self.new_block();
        let neg_inf = self.new_block();
        let pos_inf = self.new_block();
        let unordered = self.binary(BinaryOp::Ne, x, x, Type::Bool);
        self.branch(unordered, nan, classify);
        self.switch_to(classify);
        let diff = self.binary(BinaryOp::Sub, x, x, Type::F54);
        let is_inf = self.binary(BinaryOp::Ne, diff, float_zero, Type::Bool);
        self.branch(is_inf, infinite, finite);
        self.switch_to(infinite);
        self.branch(negative, neg_inf, pos_inf);
        for (block, literal) in [(nan, &b"NaN"[..]), (neg_inf, b"-inf"), (pos_inf, b"inf")] {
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
        let measure = self.new_block();
        self.branch(negative, negate, measure);
        self.switch_to(negate);
        self.emit(MirStmt::Binary {
            dst: mag,
            op: BinaryOp::Sub,
            lhs: float_zero,
            rhs: x,
        });
        self.set_term(MirTerm::Goto(measure));
        self.switch_to(measure);
        let limit = self.word(btvm::core::H - 1);
        let limit = self.coerce_temp(limit, Type::F54);
        let scientific = self.binary(BinaryOp::Ge, mag, limit, Type::Bool);
        let exp = self.word(0);
        let normalize = self.new_block();
        let convert = self.new_block();
        self.branch(scientific, normalize, convert);
        self.switch_to(normalize);
        for (literal, step) in [("1e100", 100), ("1e10", 10), ("10", 1)] {
            let factor = self.new_temp(Type::F54);
            let value =
                crate::btf_lit::parse_decimal_btf(literal, false, btvm::btf::FloatFormat::Float54)
                    .expect("valid decimal scaling factor");
            self.emit(MirStmt::ConstFloat { dst: factor, value });
            let step = self.word(step);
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
                rhs: step,
            });
            self.set_term(MirTerm::Goto(check));
            self.switch_to(next);
        }
        self.set_term(MirTerm::Goto(convert));

        self.switch_to(convert);
        let whole = self.new_temp(Type::I27);
        self.emit(MirStmt::FloatToInt {
            dst: whole,
            src: mag,
        });
        let integral = self.coerce_temp(whole, Type::F54);
        let fraction = self.binary(BinaryOp::Sub, mag, integral, Type::F54);
        // Round to the nearest millionth using truncating FTOI and integer division.
        let scale = self.word(2_000_000);
        let scale = self.coerce_temp(scale, Type::F54);
        let scaled = self.binary(BinaryOp::Mul, fraction, scale, Type::F54);
        let truncated = self.new_temp(Type::I27);
        self.emit(MirStmt::FloatToInt {
            dst: truncated,
            src: scaled,
        });
        let one = self.word(1);
        let two = self.word(2);
        let rounded = self.binary(BinaryOp::Add, truncated, one, Type::I27);
        let millionths = self.binary(BinaryOp::Div, rounded, two, Type::I27);
        let million = self.word(1_000_000);
        let carry = self.binary(BinaryOp::Div, millionths, million, Type::I27);
        let integer = self.binary(BinaryOp::Add, whole, carry, Type::I27);
        let digits = self.binary(BinaryOp::Mod, millionths, million, Type::I27);
        let suffix = self.word(7); // Decimal point and up to six fractional digits.
        let ten = self.word(10);
        let exp_width = self.new_temp(Type::I27);
        let exponent = self.new_block();
        let carry_exponent = self.new_block();
        let measure_exponent = self.new_block();
        let mantissa = self.new_block();
        self.branch(scientific, exponent, mantissa);
        self.switch_to(exponent);
        let overflow = self.binary(BinaryOp::Ge, integer, ten, Type::Bool);
        self.branch(overflow, carry_exponent, measure_exponent);
        self.switch_to(carry_exponent);
        self.emit(MirStmt::Copy {
            dst: integer,
            src: one,
        });
        self.emit(MirStmt::Copy {
            dst: digits,
            src: zero,
        });
        self.emit(MirStmt::Binary {
            dst: exp,
            op: BinaryOp::Add,
            lhs: exp,
            rhs: one,
        });
        self.set_term(MirTerm::Goto(measure_exponent));
        self.switch_to(measure_exponent);
        let width = self.decimal_width(exp);
        self.emit(MirStmt::Copy {
            dst: exp_width,
            src: width,
        });
        let extra = self.binary(BinaryOp::Add, exp_width, one, Type::I27);
        self.emit(MirStmt::Binary {
            dst: suffix,
            op: BinaryOp::Add,
            lhs: suffix,
            rhs: extra,
        });
        self.set_term(MirTerm::Goto(mantissa));
        self.switch_to(mantissa);
        let point = self.write_decimal(integer, negative, out, Some(suffix));
        let dot = self.byte_place(addr(out), point);
        self.emit(MirStmt::ConstInt {
            dst: dot,
            value: 46,
        });
        let ascii_zero = self.word(48);
        let divisor = self.word(100_000);
        let index = self.binary(BinaryOp::Add, point, one, Type::I27);
        let write = self.new_block();
        self.set_term(MirTerm::Goto(write));
        self.switch_to(write);
        let digit = self.binary(BinaryOp::Div, digits, divisor, Type::I27);
        let ascii = self.binary(BinaryOp::Add, digit, ascii_zero, Type::I27);
        let byte = self.byte_place(addr(out), index);
        self.emit(MirStmt::NarrowInt {
            dst: byte,
            src: ascii,
        });
        self.emit(MirStmt::Binary {
            dst: index,
            op: BinaryOp::Add,
            lhs: index,
            rhs: one,
        });
        self.emit(MirStmt::Binary {
            dst: digits,
            op: BinaryOp::Mod,
            lhs: digits,
            rhs: divisor,
        });
        self.emit(MirStmt::Binary {
            dst: divisor,
            op: BinaryOp::Div,
            lhs: divisor,
            rhs: ten,
        });
        let more = self.binary(BinaryOp::Ne, digits, zero, Type::Bool);
        let finish = self.new_block();
        self.branch(more, write, finish);
        self.switch_to(finish);
        self.emit(MirStmt::Copy {
            dst: len(out),
            src: index,
        });
        let write_exponent = self.new_block();
        self.branch(scientific, write_exponent, done);
        self.switch_to(write_exponent);
        let marker = self.byte_place(addr(out), index);
        self.emit(MirStmt::ConstInt {
            dst: marker,
            value: i64::from(b'e'),
        });
        let start = self.binary(BinaryOp::Add, index, one, Type::I27);
        let end = self.binary(BinaryOp::Add, start, exp_width, Type::I27);
        self.emit(MirStmt::Copy {
            dst: len(out),
            src: end,
        });
        self.write_decimal_digits(exp, out, end);
        self.set_term(MirTerm::Goto(done));
        self.switch_to(done);
    }
}
