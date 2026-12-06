use super::super::*;

impl Parser {
    pub(in crate::parser) fn parse_postfix(
        &mut self,
        mut expr: Expr,
        in_header: bool,
    ) -> Result<Expr, CompileError> {
        loop {
            match self.peek().kind {
                TokenKind::LBrace if !in_header => {
                    let Some((type_path, generics)) = expr_to_type_path_and_generics(&expr) else {
                        break;
                    };
                    expr = self.parse_struct_lit(type_path, generics, expr.span)?;
                }
                TokenKind::Dot => {
                    self.advance();
                    if let TokenKind::IntLit(idx_str) = self.peek().kind.clone() {
                        let mtok = self.advance();
                        let span = expr.span.merge(mtok.span);
                        expr = Expr {
                            kind: ExprKind::MemberAccess {
                                target: Box::new(expr),
                                member: idx_str,
                            },
                            span,
                        };
                        continue;
                    }
                    if let TokenKind::FloatLit(raw) = self.peek().kind.clone()
                        && let Some((a, b)) = raw.split_once('.')
                        && !a.is_empty()
                        && !b.is_empty()
                        && a.bytes().all(|c| c.is_ascii_digit())
                        && b.bytes().all(|c| c.is_ascii_digit())
                    {
                        let mtok = self.advance();
                        let span = expr.span.merge(mtok.span);
                        let first = Expr {
                            kind: ExprKind::MemberAccess {
                                target: Box::new(expr),
                                member: a.to_string(),
                            },
                            span,
                        };
                        expr = Expr {
                            kind: ExprKind::MemberAccess {
                                target: Box::new(first),
                                member: b.to_string(),
                            },
                            span,
                        };
                        continue;
                    }
                    let (member, mspan) =
                        self.expect_method_name("expected member name after '.'")?;
                    let generics = self.try_parse_generic_args(!in_header);
                    if self.peek().kind == TokenKind::LParen {
                        let (args, end) = self.parse_arg_list()?;
                        let span = expr.span.merge(end);
                        expr = Expr {
                            kind: ExprKind::MemberCall {
                                target: Box::new(expr),
                                member,
                                generics,
                                args,
                            },
                            span,
                        };
                    } else if !generics.is_empty()
                        && !in_header
                        && self.peek().kind == TokenKind::LBrace
                    {
                        let span = expr.span.merge(mspan);
                        let member_expr = Expr {
                            kind: ExprKind::MemberAccess {
                                target: Box::new(expr),
                                member,
                            },
                            span,
                        };
                        let Some((type_path, base_generics)) =
                            expr_to_type_path_and_generics(&member_expr)
                        else {
                            return Err(CompileError::new(
                                span,
                                "invalid type path for struct literal",
                            ));
                        };
                        if !base_generics.is_empty() {
                            return Err(CompileError::new(
                                span,
                                "unexpected generic arguments on module prefix",
                            ));
                        }
                        expr = self.parse_struct_lit(type_path, generics, span)?;
                    } else if !generics.is_empty() && self.peek().kind == TokenKind::Dot {
                        let span = expr.span.merge(mspan);
                        let member_expr = Expr {
                            kind: ExprKind::MemberAccess {
                                target: Box::new(expr),
                                member,
                            },
                            span,
                        };
                        expr = Expr {
                            kind: ExprKind::GenericInst {
                                target: Box::new(member_expr),
                                generics,
                            },
                            span: span.merge(self.tokens[self.pos - 1].span),
                        };
                    } else if generics.is_empty() {
                        let span = expr.span.merge(mspan);
                        expr = Expr {
                            kind: ExprKind::MemberAccess {
                                target: Box::new(expr),
                                member,
                            },
                            span,
                        };
                    } else {
                        return Err(CompileError::new(
                            self.peek().span,
                            "expected '(' or '.' after generic arguments",
                        ));
                    }
                }
                TokenKind::LBracket => {
                    self.advance();
                    let idx = self.parse_expr(false)?;
                    let close = self.expect(TokenKind::RBracket, "expected ']'")?;
                    let span = expr.span.merge(close.span);
                    expr = Expr {
                        kind: ExprKind::Index {
                            target: Box::new(expr),
                            index: Box::new(idx),
                        },
                        span,
                    };
                }
                TokenKind::LParen => {
                    let (args, end) = self.parse_arg_list()?;
                    let span = expr.span.merge(end);
                    expr = Expr {
                        kind: ExprKind::Call {
                            callee: Box::new(expr),
                            generics: Vec::new(),
                            args,
                        },
                        span,
                    };
                }
                TokenKind::Question => {
                    let span = expr.span.merge(self.advance().span);
                    expr = Expr {
                        kind: ExprKind::Try(Box::new(expr)),
                        span,
                    };
                }
                TokenKind::Lt if self.looks_like_generic_call_or_member(!in_header) => {
                    let generics = self.try_parse_generic_args(!in_header);
                    if self.peek().kind == TokenKind::LParen {
                        let (args, end) = self.parse_arg_list()?;
                        let span = expr.span.merge(end);
                        expr = Expr {
                            kind: ExprKind::Call {
                                callee: Box::new(expr),
                                generics,
                                args,
                            },
                            span,
                        };
                    } else if !in_header && self.peek().kind == TokenKind::LBrace {
                        let Some((type_path, base_generics)) =
                            expr_to_type_path_and_generics(&expr)
                        else {
                            return Err(CompileError::new(
                                expr.span,
                                "invalid type path for generic struct literal",
                            ));
                        };
                        if !base_generics.is_empty() {
                            return Err(CompileError::new(
                                expr.span,
                                "duplicate generic argument list on struct literal",
                            ));
                        }
                        expr = self.parse_struct_lit(type_path, generics, expr.span)?;
                    } else if self.peek().kind == TokenKind::Dot {
                        let span = expr.span.merge(self.tokens[self.pos - 1].span);
                        expr = Expr {
                            kind: ExprKind::GenericInst {
                                target: Box::new(expr),
                                generics,
                            },
                            span,
                        };
                    } else {
                        return Err(CompileError::new(
                            self.peek().span,
                            "expected '(' or '.' after generic call arguments",
                        ));
                    }
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    pub(in crate::parser) fn looks_like_generic_followed_by_dot(&self) -> bool {
        if self.peek().kind != TokenKind::Lt {
            return false;
        }
        let mut depth = 0usize;
        let mut idx = self.pos;
        while idx < self.tokens.len() {
            match &self.tokens[idx].kind {
                TokenKind::Lt => depth += 1,
                TokenKind::Gt => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return matches!(
                            self.tokens.get(idx + 1).map(|t| &t.kind),
                            Some(TokenKind::Dot)
                        );
                    }
                }
                TokenKind::Ident(_)
                | TokenKind::IntLit(_)
                | TokenKind::Dot
                | TokenKind::Comma
                | TokenKind::LParen
                | TokenKind::RParen
                | TokenKind::Colon
                | TokenKind::Arrow
                | TokenKind::Kw(Kw::Var | Kw::Val | Kw::Move | Kw::Func)
                | TokenKind::Question => {}
                _ => return false,
            }
            idx += 1;
        }
        false
    }

    pub(in crate::parser) fn looks_like_generic_call_or_member(&self, allow_lbrace: bool) -> bool {
        if self.peek().kind != TokenKind::Lt {
            return false;
        }
        let mut depth = 0usize;
        let mut idx = self.pos;
        while idx < self.tokens.len() {
            match &self.tokens[idx].kind {
                TokenKind::Lt => depth += 1,
                TokenKind::Gt => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let after = self.tokens.get(idx + 1).map(|t| &t.kind);
                        return matches!(after, Some(TokenKind::LParen | TokenKind::Dot))
                            || (allow_lbrace && matches!(after, Some(TokenKind::LBrace)));
                    }
                }
                TokenKind::Ident(_)
                | TokenKind::IntLit(_)
                | TokenKind::Dot
                | TokenKind::Comma
                | TokenKind::LParen
                | TokenKind::RParen
                | TokenKind::Colon
                | TokenKind::Arrow
                | TokenKind::Kw(Kw::Var | Kw::Val | Kw::Move | Kw::Func)
                | TokenKind::Question => {}
                _ => return false,
            }
            idx += 1;
        }
        false
    }

    pub(in crate::parser) fn try_parse_generic_args(&mut self, allow_lbrace: bool) -> Vec<TypeArg> {
        if !self.looks_like_generic_call_or_member(allow_lbrace) {
            return Vec::new();
        }
        let saved = self.pos;
        self.advance(); // '<'
        let mut out = Vec::new();
        while let Ok(t) = self.parse_type_arg() {
            out.push(t);
            if self.peek().kind == TokenKind::Comma {
                self.advance();
            } else {
                break;
            }
        }
        if self.peek().kind == TokenKind::Gt {
            self.advance();
            out
        } else {
            self.pos = saved;
            Vec::new()
        }
    }

    pub(in crate::parser) fn parse_arg_list(&mut self) -> Result<(Vec<Expr>, Span), CompileError> {
        self.expect(TokenKind::LParen, "expected '('")?;
        let mut args = Vec::new();
        while self.peek().kind != TokenKind::RParen {
            if self.peek().kind == TokenKind::Ellipsis {
                let start = self.advance().span;
                let inner = self.parse_expr(false)?;
                args.push(Expr {
                    span: start.merge(inner.span),
                    kind: ExprKind::Spread(Box::new(inner)),
                });
            } else {
                args.push(self.parse_expr(false)?);
            }
            if self.peek().kind == TokenKind::Comma {
                self.advance();
            } else {
                break;
            }
        }
        let close = self.expect(TokenKind::RParen, "expected ')'")?;
        Ok((args, close.span))
    }

    pub(in crate::parser) fn parse_if_expr(&mut self, if_span: Span) -> Result<Expr, CompileError> {
        let cond = self.parse_expr(true)?;
        self.skip_newlines();
        let then_block = self.parse_block()?;
        self.skip_newlines();
        self.expect(
            TokenKind::Kw(Kw::Else),
            "if expression requires 'else' branch",
        )?;
        self.skip_newlines();
        let else_block = if self.peek().kind == TokenKind::Kw(Kw::If) {
            let elif_tok = self.advance();
            let nested = self.parse_if_expr(elif_tok.span)?;
            let nspan = nested.span;
            Block {
                stmts: vec![Stmt::Expr {
                    expr: nested,
                    span: nspan,
                }],
                span: nspan,
            }
        } else {
            self.parse_block()?
        };
        let span = if_span.merge(else_block.span);
        Ok(Expr {
            kind: ExprKind::IfExpr {
                cond: Box::new(cond),
                then_block,
                else_block,
            },
            span,
        })
    }
}

pub(in crate::parser) fn expr_to_type_path_and_generics(
    expr: &Expr,
) -> Option<(Vec<String>, Vec<TypeArg>)> {
    match &expr.kind {
        ExprKind::Ident(s) => Some((vec![s.clone()], Vec::new())),
        ExprKind::GenericInst { target, generics } => {
            let (path, inner) = expr_to_type_path_and_generics(target)?;
            if !inner.is_empty() {
                return None;
            }
            Some((path, generics.clone()))
        }
        ExprKind::MemberAccess { target, member } => {
            let (mut path, generics) = expr_to_type_path_and_generics(target)?;
            if !generics.is_empty() {
                return None;
            }
            path.push(member.clone());
            Some((path, Vec::new()))
        }
        _ => None,
    }
}

pub(in crate::parser) fn expr_to_assign_target(expr: Expr) -> Option<AssignTarget> {
    let span = expr.span;
    let mut steps = Vec::new();
    let mut cur = expr;
    loop {
        let cur_span = cur.span;
        match cur.kind {
            ExprKind::Ident(base) => {
                steps.reverse();
                return Some(AssignTarget {
                    root: AssignRoot::Ident(base),
                    steps,
                    span,
                });
            }
            ExprKind::Unary {
                op: UnaryOp::Deref,
                expr: ptr,
            } => {
                steps.reverse();
                return Some(AssignTarget {
                    root: AssignRoot::Deref(ptr),
                    steps,
                    span,
                });
            }
            ExprKind::MemberAccess { target, member } => {
                steps.push(AssignStep::Field(member, cur_span));
                cur = *target;
            }
            ExprKind::Index { target, index } => {
                steps.push(AssignStep::Index(index, cur_span));
                cur = *target;
            }
            _ => return None,
        }
    }
}

pub(in crate::parser) fn assign_op(kind: &TokenKind) -> Option<AssignOp> {
    match kind {
        TokenKind::Eq => Some(AssignOp::Assign),
        TokenKind::PlusEq => Some(AssignOp::AddAssign),
        TokenKind::MinusEq => Some(AssignOp::SubAssign),
        TokenKind::StarEq => Some(AssignOp::MulAssign),
        TokenKind::SlashEq => Some(AssignOp::DivAssign),
        TokenKind::PercentEq => Some(AssignOp::ModAssign),
        _ => None,
    }
}

pub(in crate::parser) fn pattern_span(p: &Pattern) -> Span {
    match p {
        Pattern::Wildcard(s)
        | Pattern::BoolLit { span: s, .. }
        | Pattern::TritLit { span: s, .. }
        | Pattern::IntLit { span: s, .. }
        | Pattern::Name { span: s, .. }
        | Pattern::Path { span: s, .. } => *s,
    }
}

pub(in crate::parser) fn stmt_span(s: &Stmt) -> Span {
    match s {
        Stmt::Binding(b) => b.span,
        Stmt::TupleDestruct { span, .. } => *span,
        Stmt::LocalFunc(f) => f.span,
        Stmt::Assign { span, .. }
        | Stmt::If { span, .. }
        | Stmt::For { span, .. }
        | Stmt::While { span, .. }
        | Stmt::Loop { span, .. }
        | Stmt::Unsafe { span, .. }
        | Stmt::Break(span)
        | Stmt::Continue(span)
        | Stmt::Return { span, .. }
        | Stmt::Expr { span, .. } => *span,
        Stmt::Asm(a) => a.span,
        Stmt::Match(m) => m.span,
    }
}
