use super::super::*;
use super::len;

impl LowerCtx<'_> {
    pub(super) fn format_float(&mut self, value: Place, out: Place) {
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
