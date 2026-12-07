//! Expression, type, and generic formatting with exact Tril operator precedence.

use std::fmt::Write;

use crate::ast::{
    BinaryOp, Block, CastKind, ClosureBody, ConstLenExpr, ElseBranch, Expr, ExprKind, GenericParam,
    ParamMode, Stmt, StringInterpPart, TypeArg, TypeRef, UnaryOp,
};
use crate::span::Span;

use super::Fmt;

pub(crate) fn expr_prec(kind: &ExprKind) -> u8 {
    match kind {
        ExprKind::Ident(_)
        | ExprKind::IntLit(_)
        | ExprKind::TritLit { .. }
        | ExprKind::FloatLit(_)
        | ExprKind::BoolLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::StringInterp(_)
        | ExprKind::NullLit
        | ExprKind::StructLit { .. }
        | ExprKind::VecLit(_)
        | ExprKind::TupleLit(_)
        | ExprKind::VecRepeat { .. }
        | ExprKind::UnsafeBlock(_)
        | ExprKind::IfExpr { .. }
        | ExprKind::Match(_) => 1,
        ExprKind::Call { .. }
        | ExprKind::MemberAccess { .. }
        | ExprKind::MemberCall { .. }
        | ExprKind::Index { .. }
        | ExprKind::Try(_)
        | ExprKind::GenericInst { .. } => 2,
        ExprKind::Unary { .. } | ExprKind::Move(_) | ExprKind::Spread(_) => 3,
        ExprKind::Cast { .. } => 4,
        ExprKind::Binary { op, .. } => binary_prec(*op),
        ExprKind::Range { .. } => 14,
        ExprKind::Closure { .. } | ExprKind::PrefixCall { .. } | ExprKind::InfixCall { .. } => 15,
    }
}

pub(crate) fn binary_prec(op: BinaryOp) -> u8 {
    match op {
        BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => 5,
        BinaryOp::Add | BinaryOp::Sub => 6,
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => 7,
        BinaryOp::Eq | BinaryOp::Ne => 8,
        BinaryOp::TritAnd => 9,
        BinaryOp::TritXor => 10,
        BinaryOp::TritOr => 11,
        BinaryOp::BoolAnd => 12,
        BinaryOp::BoolOr => 13,
    }
}

fn binary_op_str(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Mod => "%",
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Lt => "<",
        BinaryOp::Le => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::Ge => ">=",
        BinaryOp::Eq => "==",
        BinaryOp::Ne => "!=",
        BinaryOp::TritAnd => "&",
        BinaryOp::TritXor => "^",
        BinaryOp::TritOr => "|",
        BinaryOp::BoolAnd => "and",
        BinaryOp::BoolOr => "or",
    }
}

fn is_right_assoc_clash(parent: BinaryOp, child: &ExprKind) -> bool {
    let ExprKind::Binary { op: c_op, .. } = child else {
        return false;
    };
    let p_prec = binary_prec(parent);
    let c_prec = binary_prec(*c_op);
    if c_prec > p_prec {
        return true;
    }
    if c_prec == p_prec {
        return matches!(
            parent,
            BinaryOp::Sub
                | BinaryOp::Div
                | BinaryOp::Mod
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
                | BinaryOp::Eq
                | BinaryOp::Ne
        );
    }
    false
}

pub(crate) fn escape_tril_string_chunk(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("\\$"),
            '\0' => out.push_str("\\0"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

impl<'a> Fmt<'a> {
    pub(crate) fn format_type_ref(&mut self, ty: &TypeRef) {
        if let Some(elems) = &ty.tuple_elems {
            self.out.push('(');
            for (i, el) in elems.iter().enumerate() {
                if i > 0 {
                    self.out.push_str(", ");
                }
                self.format_type_ref(el);
            }
            if elems.len() == 1 {
                self.out.push(',');
            }
            self.out.push(')');
            return;
        }
        if let Some(sig) = &ty.func_sig {
            if ty.is_var {
                self.out.push_str("var ");
            }
            self.out.push_str("func(");
            for (i, (mode, pty)) in sig.params.iter().enumerate() {
                if i > 0 {
                    self.out.push_str(", ");
                }
                match mode {
                    ParamMode::Val => {}
                    ParamMode::Var => self.out.push_str("var "),
                    ParamMode::Move => self.out.push_str("move "),
                }
                self.format_type_ref(pty);
            }
            self.out.push_str(") -> ");
            self.format_type_ref(&sig.ret);
            return;
        }
        if ty.is_var {
            self.out.push_str("var ");
        }
        self.out.push_str(&ty.path.join("."));
        if !ty.generics.is_empty() {
            self.format_type_args(&ty.generics);
        }
        if ty.nullable {
            self.out.push('?');
        }
    }

    pub(crate) fn format_generic_params(&mut self, generics: &[GenericParam]) {
        if generics.is_empty() {
            return;
        }
        self.out.push('<');
        for (i, gp) in generics.iter().enumerate() {
            if i > 0 {
                self.out.push_str(", ");
            }
            match gp {
                GenericParam::Type { name, bounds, .. } => {
                    self.out.push_str(name);
                    if !bounds.is_empty() {
                        self.out.push_str(": ");
                        for (bi, b) in bounds.iter().enumerate() {
                            if bi > 0 {
                                self.out.push_str(" + ");
                            }
                            self.format_type_ref(b);
                        }
                    }
                }
                GenericParam::Const { name, ty, .. } => {
                    self.out.push_str("const ");
                    self.out.push_str(name);
                    if let Some(t) = ty {
                        self.out.push_str(": ");
                        self.format_type_ref(t);
                    }
                }
            }
        }
        self.out.push('>');
    }

    pub(crate) fn format_type_args(&mut self, args: &[TypeArg]) {
        if args.is_empty() {
            return;
        }
        self.out.push('<');
        for (i, arg) in args.iter().enumerate() {
            if i > 0 {
                self.out.push_str(", ");
            }
            match arg {
                TypeArg::Type(t) => self.format_type_ref(t),
                TypeArg::ConstInt(n, _) => {
                    let _ = write!(self.out, "{n}");
                }
            }
        }
        self.out.push('>');
    }

    pub(crate) fn format_expr(&mut self, expr: &Expr, in_header: bool) {
        self.format_expr_with_parens(expr, false, in_header);
    }

    fn format_child_max_prec(&mut self, expr: &Expr, max_prec: u8, in_header: bool) {
        let p = expr_prec(&expr.kind);
        let need_parens =
            p > max_prec || (in_header && matches!(expr.kind, ExprKind::StructLit { .. }));
        self.format_expr_with_parens(expr, need_parens, in_header);
    }

    fn format_expr_with_parens(&mut self, expr: &Expr, parens: bool, in_header: bool) {
        if parens || (in_header && matches!(expr.kind, ExprKind::StructLit { .. })) {
            self.out.push('(');
            self.format_expr_inner(expr, false);
            self.out.push(')');
        } else {
            self.format_expr_inner(expr, in_header);
        }
    }

    fn try_format_inline(&mut self, f: impl FnOnce(&mut Fmt<'a>)) -> Option<String> {
        let start_next = self.comments.next;
        let start_last = self.comments.last_line;
        let mut sub = Fmt::sub(
            self.src,
            self.indent,
            start_next,
            start_last,
            &self.comments,
        );
        f(&mut sub);
        if sub.out.contains('\n') || sub.out.len() > 88 {
            return None;
        }
        self.comments.next = sub.comments.next;
        self.comments.last_line = sub.comments.last_line;
        Some(sub.out)
    }

    fn format_arg_list(&mut self, args: &[Expr], outer_span: Span) {
        let has_comments = self.comments.has_comment_in_span(outer_span);
        if !has_comments
            && args.len() <= 6
            && let Some(inline) = self.try_format_inline(|sub| {
                sub.out.push('(');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        sub.out.push_str(", ");
                    }
                    sub.format_expr(a, false);
                }
                sub.out.push(')');
            })
            && self.cur_col() + inline.len() <= 100
        {
            self.out.push_str(&inline);
            return;
        }
        if args.is_empty() && !has_comments {
            self.out.push_str("()");
            return;
        }
        self.out.push_str("(\n");
        self.indent += 1;
        for (i, a) in args.iter().enumerate() {
            self.comments
                .emit_leading(a.span.start, false, self.indent, &mut self.out);
            self.write_indent();
            self.format_expr(a, false);
            if i + 1 < args.len() {
                self.out.push(',');
            }
            self.comments
                .emit_trailing_on_line(a.span.line, &mut self.out);
            self.out.push('\n');
            self.comments.last_line = self.line_of_offset(a.span.end);
        }
        self.comments
            .emit_leading(outer_span.end, false, self.indent, &mut self.out);
        self.indent -= 1;
        self.write_indent();
        self.out.push(')');
    }

    fn format_expr_inner(&mut self, expr: &Expr, in_header: bool) {
        match &expr.kind {
            ExprKind::Spread(inner) => {
                self.out.push_str("...");
                self.format_child_max_prec(inner, 3, false);
            }
            ExprKind::Try(inner) => {
                self.format_child_max_prec(inner, 2, in_header);
                self.out.push('?');
            }
            ExprKind::GenericInst { target, generics } => {
                self.format_child_max_prec(target, 2, in_header);
                self.format_type_args(generics);
            }
            ExprKind::Ident(name) => self.out.push_str(name),
            ExprKind::IntLit(raw) | ExprKind::FloatLit(raw) => self.out.push_str(raw),
            ExprKind::TritLit { raw, .. } => {
                self.out.push_str("0t");
                self.out.push_str(raw);
            }
            ExprKind::BoolLit(b) => self.out.push_str(if *b { "true" } else { "false" }),
            ExprKind::NullLit => self.out.push_str("null"),
            ExprKind::StringLit(val) => {
                if let Some(raw) = self.src.get(expr.span.start..expr.span.end)
                    && ((raw.starts_with('"') && raw.ends_with('"'))
                        || (raw.starts_with('\'') && raw.ends_with('\'')))
                    && raw.len() >= 2
                    && !raw.contains('\n')
                    && !raw.contains('\r')
                {
                    self.out.push_str(raw);
                } else {
                    self.out.push('"');
                    escape_tril_string_chunk(val, &mut self.out);
                    self.out.push('"');
                }
            }
            ExprKind::StringInterp(parts) => {
                self.out.push('"');
                for part in parts {
                    match part {
                        StringInterpPart::Literal(lit, _) => {
                            escape_tril_string_chunk(lit, &mut self.out);
                        }
                        StringInterpPart::Expr(inner) => {
                            self.out.push_str("${");
                            self.format_expr(inner, false);
                            self.out.push('}');
                        }
                    }
                }
                self.out.push('"');
            }
            ExprKind::Move(inner) => {
                self.out.push_str("move ");
                self.format_child_max_prec(inner, 3, in_header);
            }
            ExprKind::UnsafeBlock(block) => {
                self.out.push_str("unsafe ");
                self.format_block(block, true);
            }
            ExprKind::VecLit(elems) => {
                let has_comments = self.comments.has_comment_in_span(expr.span);
                if !has_comments
                    && let Some(inline) = self.try_format_inline(|sub| {
                        sub.out.push('[');
                        for (i, e) in elems.iter().enumerate() {
                            if i > 0 {
                                sub.out.push_str(", ");
                            }
                            sub.format_expr(e, false);
                        }
                        sub.out.push(']');
                    })
                    && self.cur_col() + inline.len() <= 100
                {
                    self.out.push_str(&inline);
                    return;
                }
                if elems.is_empty() && !has_comments {
                    self.out.push_str("[]");
                    return;
                }
                self.out.push_str("[\n");
                self.indent += 1;
                for (i, e) in elems.iter().enumerate() {
                    self.comments
                        .emit_leading(e.span.start, false, self.indent, &mut self.out);
                    self.write_indent();
                    self.format_expr(e, false);
                    if i + 1 < elems.len() {
                        self.out.push(',');
                    }
                    self.comments
                        .emit_trailing_on_line(e.span.line, &mut self.out);
                    self.out.push('\n');
                    self.comments.last_line = self.line_of_offset(e.span.end);
                }
                self.comments
                    .emit_leading(expr.span.end, false, self.indent, &mut self.out);
                self.indent -= 1;
                self.write_indent();
                self.out.push(']');
            }
            ExprKind::TupleLit(elems) => {
                self.out.push('(');
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.format_expr(e, false);
                }
                if elems.len() == 1 {
                    self.out.push(',');
                }
                self.out.push(')');
            }
            ExprKind::VecRepeat { value, len, .. } => {
                self.out.push('[');
                self.format_expr(value, false);
                self.out.push_str("; ");
                match len {
                    ConstLenExpr::Literal(n) => {
                        let _ = write!(self.out, "{n}");
                    }
                    ConstLenExpr::Param(name) => self.out.push_str(name),
                }
                self.out.push(']');
            }
            ExprKind::StructLit {
                type_path,
                generics,
                fields,
            } => {
                self.out.push_str(&type_path.join("."));
                self.format_type_args(generics);
                let has_comments = self.comments.has_comment_in_span(expr.span);
                if !has_comments
                    && let Some(inline) = self.try_format_inline(|sub| {
                        if fields.is_empty() {
                            sub.out.push_str(" {}");
                        } else {
                            sub.out.push_str(" { ");
                            for (i, (fname, fval, _)) in fields.iter().enumerate() {
                                if i > 0 {
                                    sub.out.push_str(", ");
                                }
                                sub.out.push_str(fname);
                                sub.out.push_str(": ");
                                sub.format_expr(fval, false);
                            }
                            sub.out.push_str(" }");
                        }
                    })
                    && self.cur_col() + inline.len() <= 100
                {
                    self.out.push_str(&inline);
                    return;
                }
                if fields.is_empty() && !has_comments {
                    self.out.push_str(" {}");
                    return;
                }
                self.out.push_str(" {\n");
                self.indent += 1;
                for (i, (fname, fval, fspan)) in fields.iter().enumerate() {
                    self.comments
                        .emit_leading(fspan.start, false, self.indent, &mut self.out);
                    self.write_indent();
                    self.out.push_str(fname);
                    self.out.push_str(": ");
                    self.format_expr(fval, false);
                    if i + 1 < fields.len() {
                        self.out.push(',');
                    }
                    self.comments
                        .emit_trailing_on_line(fspan.line, &mut self.out);
                    self.out.push('\n');
                    self.comments.last_line = self.line_of_offset(fspan.end);
                }
                self.comments
                    .emit_leading(expr.span.end, false, self.indent, &mut self.out);
                self.indent -= 1;
                self.write_indent();
                self.out.push('}');
            }
            ExprKind::Call {
                callee,
                generics,
                args,
            } => {
                self.format_child_max_prec(callee, 2, in_header);
                self.format_type_args(generics);
                self.format_arg_list(args, expr.span);
            }
            ExprKind::MemberAccess { target, member } => {
                self.format_child_max_prec(target, 2, in_header);
                self.out.push('.');
                self.out.push_str(member);
            }
            ExprKind::MemberCall {
                target,
                member,
                generics,
                args,
            } => {
                self.format_child_max_prec(target, 2, in_header);
                self.out.push('.');
                self.out.push_str(member);
                self.format_type_args(generics);
                self.format_arg_list(args, expr.span);
            }
            ExprKind::Index { target, index } => {
                self.format_child_max_prec(target, 2, in_header);
                self.out.push('[');
                self.format_expr(index, false);
                self.out.push(']');
            }
            ExprKind::PrefixCall { callee, arg } => {
                self.out.push_str(callee);
                self.out.push(' ');
                self.format_child_max_prec(arg, 3, in_header);
            }
            ExprKind::InfixCall { lhs, method, rhs } => {
                self.format_child_max_prec(lhs, 3, in_header);
                self.out.push(' ');
                self.out.push_str(method);
                self.out.push(' ');
                self.format_child_max_prec(rhs, 3, in_header);
            }
            ExprKind::Unary { op, expr: inner } => {
                let s = match op {
                    UnaryOp::Neg => "-",
                    UnaryOp::NotBool => "!",
                    UnaryOp::NotTrit => "~",
                    UnaryOp::Deref => "*",
                };
                self.out.push_str(s);
                self.format_child_max_prec(inner, 3, in_header);
            }
            ExprKind::Binary { op, lhs, rhs } => {
                let p = binary_prec(*op);
                let l_need = expr_prec(&lhs.kind) > p
                    || (matches!(p, 7 | 8)
                        && matches!(lhs.kind, ExprKind::Binary { op: lop, .. } if matches!(binary_prec(lop), 7 | 8)));
                self.format_expr_with_parens(lhs, l_need, in_header);
                self.out.push(' ');
                self.out.push_str(binary_op_str(*op));
                self.out.push(' ');
                let r_need = expr_prec(&rhs.kind) > p
                    || is_right_assoc_clash(*op, &rhs.kind)
                    || (matches!(p, 7 | 8)
                        && matches!(rhs.kind, ExprKind::Binary { op: rop, .. } if matches!(binary_prec(rop), 7 | 8)));
                self.format_expr_with_parens(rhs, r_need, in_header);
            }
            ExprKind::Cast {
                kind,
                expr: inner,
                target,
            } => {
                self.format_child_max_prec(inner, 4, in_header);
                self.out.push_str(match kind {
                    CastKind::As => " as ",
                    CastKind::To => " to ",
                });
                self.format_type_ref(target);
            }
            ExprKind::Range {
                start,
                end,
                inclusive,
            } => {
                self.format_child_max_prec(start, 13, in_header);
                self.out.push_str(if *inclusive { "..=" } else { ".." });
                self.format_child_max_prec(end, 13, in_header);
            }
            ExprKind::IfExpr {
                cond,
                then_block,
                else_block,
            } => self.format_if_expr(cond, then_block, else_block),
            ExprKind::Match(m) => self.format_match(m),
            ExprKind::Closure {
                params,
                return_type,
                body,
            } => {
                if params.is_empty() {
                    self.out.push_str("||");
                } else {
                    self.out.push('|');
                    for (i, p) in params.iter().enumerate() {
                        if i > 0 {
                            self.out.push_str(", ");
                        }
                        match p.mode {
                            ParamMode::Val => {}
                            ParamMode::Var => self.out.push_str("var "),
                            ParamMode::Move => self.out.push_str("move "),
                        }
                        self.out.push_str(&p.name);
                        if let Some(ty) = &p.ty {
                            self.out.push_str(": ");
                            self.format_type_ref(ty);
                        }
                    }
                    self.out.push('|');
                }
                if let Some(ret) = return_type {
                    self.out.push_str(" -> ");
                    self.format_type_ref(ret);
                }
                self.out.push(' ');
                match body {
                    ClosureBody::Expr(e) => self.format_expr(e, false),
                    ClosureBody::Block(b) => self.format_block(b, true),
                }
            }
        }
    }

    fn format_if_expr(&mut self, cond: &Expr, then_block: &Block, else_block: &Block) {
        self.out.push_str("if ");
        self.format_expr(cond, true);
        self.out.push(' ');
        self.format_block(then_block, true);
        self.out.push_str(" else ");
        self.format_if_expr_else_block(else_block);
    }

    fn format_if_expr_else_block(&mut self, else_block: &Block) {
        if else_block.stmts.len() == 1 && !self.comments.has_comment_in_span(else_block.span) {
            match &else_block.stmts[0] {
                Stmt::Expr {
                    expr:
                        Expr {
                            kind:
                                ExprKind::IfExpr {
                                    cond,
                                    then_block,
                                    else_block: nested_else,
                                },
                            ..
                        },
                    ..
                } => {
                    self.format_if_expr(cond, then_block, nested_else);
                    return;
                }
                Stmt::If {
                    cond,
                    then_block,
                    else_branch: Some(else_branch),
                    ..
                } => {
                    self.format_if_stmt_as_expr(cond, then_block, else_branch);
                    return;
                }
                _ => {}
            }
        }
        self.format_block(else_block, true);
    }

    fn format_if_stmt_as_expr(
        &mut self,
        cond: &Expr,
        then_block: &Block,
        else_branch: &ElseBranch,
    ) {
        self.out.push_str("if ");
        self.format_expr(cond, true);
        self.out.push(' ');
        self.format_block(then_block, true);
        self.out.push_str(" else ");
        match else_branch {
            ElseBranch::ElseIf(inner) => {
                if let Stmt::If {
                    cond: c2,
                    then_block: tb2,
                    else_branch: Some(eb2),
                    ..
                } = inner.as_ref()
                {
                    self.format_if_stmt_as_expr(c2, tb2, eb2);
                } else {
                    self.format_stmt_inline(inner);
                }
            }
            ElseBranch::Block(b) => self.format_if_expr_else_block(b),
        }
    }
}
