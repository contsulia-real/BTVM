//! Statement, block, pattern, match, and inline-asm formatting.

use crate::ast::{
    AsmBlock, AssignOp, AssignRoot, AssignStep, AssignTarget, Block, ElseBranch, Expr, MatchBody,
    MatchNode, Mutability, Pattern, PatternBinding, Stmt,
};

use super::Fmt;

pub(crate) fn stmt_span(stmt: &Stmt) -> crate::span::Span {
    match stmt {
        Stmt::For { span, .. }
        | Stmt::TupleDestruct { span, .. }
        | Stmt::Assign { span, .. }
        | Stmt::If { span, .. }
        | Stmt::While { span, .. }
        | Stmt::Loop { span, .. }
        | Stmt::Unsafe { span, .. }
        | Stmt::Return { span, .. }
        | Stmt::Expr { span, .. } => *span,
        Stmt::Binding(b) => b.span,
        Stmt::LocalFunc(f) => f.span,
        Stmt::Asm(a) => a.span,
        Stmt::Match(m) => m.span,
        Stmt::Break(sp) | Stmt::Continue(sp) => *sp,
    }
}

impl<'a> Fmt<'a> {
    pub(crate) fn format_block(&mut self, block: &Block, inline_simple: bool) {
        let has_comments = self.comments.has_comment_in_span(block.span);
        if block.stmts.is_empty() && !has_comments {
            self.out.push_str("{}");
            self.comments.last_line = self.line_of_offset(block.span.end);
            return;
        }
        if inline_simple && !has_comments && block.stmts.len() == 1 {
            let can_inline = matches!(
                &block.stmts[0],
                Stmt::Expr { .. } | Stmt::Return { .. } | Stmt::Break(_) | Stmt::Continue(_)
            );
            if can_inline {
                let start_next = self.comments.next;
                let start_last = self.comments.last_line;
                let mut sub = Fmt::sub(self.src, 0, start_next, start_last, &self.comments);
                sub.format_stmt_inline(&block.stmts[0]);
                if !sub.out.contains('\n') && self.cur_col() + sub.out.len() + 4 <= 100 {
                    self.comments.next = sub.comments.next;
                    self.out.push_str("{ ");
                    self.out.push_str(&sub.out);
                    self.out.push_str(" }");
                    self.comments.last_line = self.line_of_offset(block.span.end);
                    return;
                }
            }
        }
        self.out.push_str("{\n");
        self.comments.last_line = block.span.line;
        self.indent += 1;
        for (i, stmt) in block.stmts.iter().enumerate() {
            let sp = stmt_span(stmt);
            let allow_blank = i > 0;
            if allow_blank
                && self
                    .comments
                    .has_blank_between(self.comments.last_line, sp.line)
                && !self.out.ends_with("\n\n")
            {
                let has_comment_before = self.comments.comments[self.comments.next..]
                    .first()
                    .is_some_and(|c| c.span.start < sp.start);
                if !has_comment_before {
                    self.out.push('\n');
                }
            }
            self.comments
                .emit_leading(sp.start, allow_blank, self.indent, &mut self.out);
            self.write_indent();
            self.format_stmt_inline(stmt);
            let end_line = self.line_of_offset(sp.end);
            self.comments.emit_trailing_on_line(end_line, &mut self.out);
            self.out.push('\n');
            self.comments.last_line = self.comments.last_line.max(end_line);
        }
        self.comments
            .emit_leading(block.span.end, true, self.indent, &mut self.out);
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
        self.comments.last_line = self.line_of_offset(block.span.end);
    }

    pub(crate) fn format_stmt_inline(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::For {
                is_var,
                var_name,
                tuple_names,
                iter,
                body,
                ..
            } => {
                self.out.push_str("for ");
                if *is_var {
                    self.out.push_str("var ");
                }
                if tuple_names.is_empty() {
                    self.out.push_str(var_name);
                } else {
                    self.out.push('(');
                    for (i, opt) in tuple_names.iter().enumerate() {
                        if i > 0 {
                            self.out.push_str(", ");
                        }
                        self.out.push_str(opt.as_deref().unwrap_or("_"));
                    }
                    self.out.push(')');
                }
                self.out.push_str(" in ");
                self.format_expr(iter, true);
                self.out.push(' ');
                self.format_block(body, false);
            }
            Stmt::Binding(b) => self.format_binding(b),
            Stmt::TupleDestruct {
                mutability,
                names,
                init,
                ..
            } => {
                self.out.push_str(match mutability {
                    Mutability::Val => "val (",
                    Mutability::Var => "var (",
                });
                for (i, opt) in names.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.out.push_str(opt.as_deref().unwrap_or("_"));
                }
                self.out.push_str(") = ");
                self.format_expr(init, false);
            }
            Stmt::LocalFunc(f) => self.format_func(f, false),
            Stmt::Assign {
                target, op, value, ..
            } => {
                self.format_assign_target(target);
                self.out.push(' ');
                self.out.push_str(match op {
                    AssignOp::Assign => "=",
                    AssignOp::AddAssign => "+=",
                    AssignOp::SubAssign => "-=",
                    AssignOp::MulAssign => "*=",
                    AssignOp::DivAssign => "/=",
                    AssignOp::ModAssign => "%=",
                });
                self.out.push(' ');
                self.format_expr(value, false);
            }
            Stmt::If {
                cond,
                then_block,
                else_branch,
                ..
            } => self.format_if_stmt(cond, then_block, else_branch.as_ref()),
            Stmt::While { cond, body, .. } => {
                self.out.push_str("while ");
                self.format_expr(cond, true);
                self.out.push(' ');
                self.format_block(body, false);
            }
            Stmt::Loop { body, .. } => {
                self.out.push_str("loop ");
                self.format_block(body, false);
            }
            Stmt::Unsafe { body, .. } => {
                self.out.push_str("unsafe ");
                self.format_block(body, true);
            }
            Stmt::Asm(asm) => self.format_asm_block(asm),
            Stmt::Match(m) => self.format_match(m),
            Stmt::Break(_) => self.out.push_str("break"),
            Stmt::Continue(_) => self.out.push_str("continue"),
            Stmt::Return { value, .. } => {
                self.out.push_str("return");
                if let Some(v) = value {
                    self.out.push(' ');
                    self.format_expr(v, false);
                }
            }
            Stmt::Expr { expr, .. } => self.format_expr(expr, false),
        }
    }

    fn format_if_stmt(
        &mut self,
        cond: &Expr,
        then_block: &Block,
        else_branch: Option<&ElseBranch>,
    ) {
        self.out.push_str("if ");
        self.format_expr(cond, true);
        self.out.push(' ');
        self.format_block(then_block, false);
        match else_branch {
            Some(ElseBranch::ElseIf(inner)) => {
                self.out.push_str(" else ");
                if let Stmt::If {
                    cond: c2,
                    then_block: tb2,
                    else_branch: eb2,
                    ..
                } = inner.as_ref()
                {
                    self.format_if_stmt(c2, tb2, eb2.as_ref());
                } else {
                    self.format_stmt_inline(inner);
                }
            }
            Some(ElseBranch::Block(b)) => {
                self.out.push_str(" else ");
                self.format_block(b, false);
            }
            None => {}
        }
    }

    fn format_assign_target(&mut self, target: &AssignTarget) {
        match &target.root {
            AssignRoot::Ident(name) => self.out.push_str(name),
            AssignRoot::Deref(expr) => {
                if target.steps.is_empty() {
                    self.out.push('*');
                    let p = super::expr::expr_prec(&expr.kind);
                    if p > 3 {
                        self.out.push('(');
                        self.format_expr(expr, false);
                        self.out.push(')');
                    } else {
                        self.format_expr(expr, false);
                    }
                } else {
                    self.out.push_str("(*");
                    let p = super::expr::expr_prec(&expr.kind);
                    if p > 3 {
                        self.out.push('(');
                        self.format_expr(expr, false);
                        self.out.push(')');
                    } else {
                        self.format_expr(expr, false);
                    }
                    self.out.push(')');
                }
            }
        }
        for step in &target.steps {
            match step {
                AssignStep::Field(f, _) => {
                    self.out.push('.');
                    self.out.push_str(f);
                }
                AssignStep::Index(idx, _) => {
                    self.out.push('[');
                    self.format_expr(idx, false);
                    self.out.push(']');
                }
            }
        }
    }

    fn format_asm_block(&mut self, asm: &AsmBlock) {
        let lines: Vec<&str> = asm
            .raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            self.out.push_str("asm {}");
        } else if lines.len() == 1 && self.cur_col() + lines[0].len() + 8 <= 100 {
            self.out.push_str("asm { ");
            self.out.push_str(lines[0]);
            self.out.push_str(" }");
        } else {
            self.out.push_str("asm {\n");
            self.indent += 1;
            for line in lines {
                let is_label = line.ends_with(':');
                if is_label && self.indent > 0 {
                    self.indent -= 1;
                    self.write_indent();
                    self.out.push_str(line);
                    self.out.push('\n');
                    self.indent += 1;
                } else {
                    self.write_indent();
                    self.out.push_str(line);
                    self.out.push('\n');
                }
            }
            self.indent -= 1;
            self.write_indent();
            self.out.push('}');
        }
    }

    pub(crate) fn format_match(&mut self, m: &MatchNode) {
        self.out.push_str("match ");
        self.format_expr(&m.scrutinee, true);
        self.out.push_str(" {\n");
        self.comments.last_line = m.scrutinee.span.line;
        self.indent += 1;
        for arm in &m.arms {
            self.comments
                .emit_leading(arm.span.start, false, self.indent, &mut self.out);
            self.write_indent();
            self.format_pattern(&arm.pattern);
            self.out.push_str(" -> ");
            match &arm.body {
                MatchBody::Expr(e) => self.format_expr(e, false),
                MatchBody::Block(b) => {
                    if b.stmts.len() == 1
                        && !self.comments.has_comment_in_span(b.span)
                        && matches!(
                            &b.stmts[0],
                            Stmt::Return { .. }
                                | Stmt::Break(_)
                                | Stmt::Continue(_)
                                | Stmt::Assign { .. }
                        )
                        && b.span.line == arm.span.line
                    {
                        self.format_stmt_inline(&b.stmts[0]);
                    } else {
                        self.format_block(b, true);
                    }
                }
            }
            let end_line = self.line_of_offset(arm.span.end);
            self.comments.emit_trailing_on_line(end_line, &mut self.out);
            self.out.push('\n');
            self.comments.last_line = end_line;
        }
        self.comments
            .emit_leading(m.span.end, true, self.indent, &mut self.out);
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
        self.comments.last_line = self.line_of_offset(m.span.end);
    }

    fn format_pattern(&mut self, pat: &Pattern) {
        match pat {
            Pattern::Wildcard(_) => self.out.push('_'),
            Pattern::BoolLit { value, .. } => {
                self.out.push_str(if *value { "true" } else { "false" });
            }
            Pattern::TritLit { raw, .. } => {
                self.out.push_str("0t");
                self.out.push_str(raw);
            }
            Pattern::IntLit { negative, raw, .. } => {
                if *negative {
                    self.out.push('-');
                }
                self.out.push_str(raw);
            }
            Pattern::Name { name, .. } => self.out.push_str(name),
            Pattern::Path {
                path,
                generics,
                bindings,
                has_parens,
                ..
            } => {
                if generics.is_empty() || path.is_empty() {
                    self.out.push_str(&path.join("."));
                    self.format_type_args(generics);
                } else {
                    let prefix = &path[..path.len() - 1];
                    let variant = &path[path.len() - 1];
                    self.out.push_str(&prefix.join("."));
                    self.format_type_args(generics);
                    self.out.push('.');
                    self.out.push_str(variant);
                }
                if *has_parens || !bindings.is_empty() {
                    self.out.push('(');
                    for (i, b) in bindings.iter().enumerate() {
                        if i > 0 {
                            self.out.push_str(", ");
                        }
                        match b {
                            PatternBinding::Wildcard(_) => self.out.push('_'),
                            PatternBinding::Ident(name, _) => self.out.push_str(name),
                        }
                    }
                    self.out.push(')');
                }
            }
        }
    }
}
