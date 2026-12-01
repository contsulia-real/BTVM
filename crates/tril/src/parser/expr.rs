//! Submodule extracted from parent module.

use super::*;

impl Parser {
    // -------------------------------------------------------------------------
    // Expression parser: LL + Pratt + §2.5 PrefixCall / InfixCall disambiguation
    // -------------------------------------------------------------------------

    pub(super) fn parse_expr(&mut self, in_header: bool) -> Result<Expr, CompileError> {
        if !self.starts_atom() {
            return self.parse_pratt(13, in_header);
        }
        let first = self.parse_atom(in_header)?;
        match &self.peek().kind {
            // Same-line `Atom Ident ...`: either `f env.arg(0)` / `f values[0]` (`PrefixCall`),
            // `a b c` / `a b(c)` / `rect move_x (-5)` (`InfixCall`), or `f x` (`PrefixCall`).
            TokenKind::Ident(_) => {
                let (mid_name, mid_span) = self.expect_ident("expected identifier")?;
                let is_attached_index = matches!(first.kind, ExprKind::Ident(_))
                    && self.peek().kind == TokenKind::LBracket
                    && mid_span.end == self.peek().span.start
                    && !self.looks_like_vec_literal();
                let expr = if matches!(self.peek().kind, TokenKind::Dot)
                    || is_attached_index
                    || (!in_header && self.peek().kind == TokenKind::LBrace)
                    || (self.peek().kind == TokenKind::Lt
                        && self.looks_like_generic_call_or_member(!in_header))
                {
                    let rhs = self.parse_atom_from_ident(mid_name, mid_span, in_header)?;
                    let ExprKind::Ident(callee) = first.kind else {
                        return Err(CompileError::new(
                            first.span,
                            "prefix call callee must be a function name",
                        ));
                    };
                    let span = first.span.merge(rhs.span);
                    Expr {
                        kind: ExprKind::PrefixCall {
                            callee,
                            arg: Box::new(rhs),
                        },
                        span,
                    }
                } else if self.starts_atom() {
                    let rhs = self.parse_atom(in_header)?;
                    let span = first.span.merge(rhs.span);
                    Expr {
                        kind: ExprKind::InfixCall {
                            lhs: Box::new(first),
                            method: mid_name,
                            rhs: Box::new(rhs),
                        },
                        span,
                    }
                } else {
                    let ExprKind::Ident(callee) = first.kind else {
                        return Err(CompileError::new(
                            first.span,
                            "prefix call callee must be a function name",
                        ));
                    };
                    let span = first.span.merge(mid_span);
                    Expr {
                        kind: ExprKind::PrefixCall {
                            callee,
                            arg: Box::new(Expr {
                                kind: ExprKind::Ident(mid_name),
                                span: mid_span,
                            }),
                        },
                        span,
                    }
                };
                self.ensure_no_paren_call_terminated()?;
                Ok(expr)
            }
            // Same-line `Ident LiteralAtom`: `f 42`, `f 0t+`, `f true`, `f 1.5`, `f "hi"`, `f null`.
            TokenKind::IntLit(_)
            | TokenKind::TritLit { .. }
            | TokenKind::FloatLit(_)
            | TokenKind::StringLit(_)
            | TokenKind::StringInterpStart(_)
            | TokenKind::Kw(Kw::True | Kw::False | Kw::Null) => {
                let ExprKind::Ident(callee) = first.kind else {
                    return Err(CompileError::new(
                        self.peek().span,
                        "unexpected expression after value without operator",
                    ));
                };
                let arg = self.parse_atom(in_header)?;
                let span = first.span.merge(arg.span);
                let expr = Expr {
                    kind: ExprKind::PrefixCall {
                        callee,
                        arg: Box::new(arg),
                    },
                    span,
                };
                self.ensure_no_paren_call_terminated()?;
                Ok(expr)
            }
            _ => self.parse_pratt_from(first, 13, in_header),
        }
    }

    pub(super) fn starts_atom(&self) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Ident(_)
                | TokenKind::IntLit(_)
                | TokenKind::TritLit { .. }
                | TokenKind::FloatLit(_)
                | TokenKind::StringLit(_)
                | TokenKind::StringInterpStart(_)
                | TokenKind::Kw(Kw::True | Kw::False | Kw::Null | Kw::Unsafe)
                | TokenKind::LParen
                | TokenKind::LBracket
        )
    }

    pub(super) fn looks_like_vec_literal(&self) -> bool {
        if self.peek().kind != TokenKind::LBracket {
            return false;
        }
        let mut depth = 0usize;
        let mut idx = self.pos;
        while idx < self.tokens.len() {
            match self.tokens[idx].kind {
                TokenKind::LBracket | TokenKind::LParen | TokenKind::LBrace => depth += 1,
                TokenKind::RBracket | TokenKind::RParen | TokenKind::RBrace => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return idx == self.pos + 1;
                    }
                }
                TokenKind::Comma | TokenKind::Semi if depth == 1 => return true,
                TokenKind::Eof => return false,
                _ => {}
            }
            idx += 1;
        }
        false
    }

    pub(super) fn ensure_no_paren_call_terminated(&self) -> Result<(), CompileError> {
        // §2.5: PrefixCall and InfixCall cannot be nested or mixed unparenthesized with binary ops.
        if self.peek_binary_op_level().is_some()
            || matches!(self.peek().kind, TokenKind::Kw(Kw::As | Kw::To))
            || self.starts_atom()
        {
            return Err(CompileError::new(
                self.peek().span,
                "parentheses required when combining prefix/infix calls with operators",
            ));
        }
        Ok(())
    }

    pub(super) fn parse_pratt(
        &mut self,
        max_prec: u8,
        in_header: bool,
    ) -> Result<Expr, CompileError> {
        let lhs = self.parse_unary(in_header)?;
        self.parse_pratt_from(lhs, max_prec, in_header)
    }

    pub(super) fn parse_pratt_from(
        &mut self,
        mut lhs: Expr,
        max_prec: u8,
        in_header: bool,
    ) -> Result<Expr, CompileError> {
        // Check chained comparisons (level 7 & 8 are non-associative).
        let mut last_cmp = false;

        loop {
            // Line continuation: newline followed by binary operator is NOT allowed unless wrapped in ().
            if self.peek().kind == TokenKind::Newline {
                break;
            }
            // Level 4: `as Type` / `to Type`
            if max_prec >= 4 && matches!(self.peek().kind, TokenKind::Kw(Kw::As | Kw::To)) {
                let kind = if self.advance().kind == TokenKind::Kw(Kw::As) {
                    CastKind::As
                } else {
                    CastKind::To
                };
                let target = self.parse_type()?;
                let span = lhs.span.merge(target.span);
                lhs = Expr {
                    kind: ExprKind::Cast {
                        kind,
                        expr: Box::new(lhs),
                        target,
                    },
                    span,
                };
                last_cmp = false;
                continue;
            }

            let Some((prec, op)) = self.peek_binary_op_level() else {
                break;
            };
            if prec > max_prec {
                break;
            }
            let is_cmp = prec == 7 || prec == 8;
            if is_cmp && last_cmp {
                return Err(CompileError::new(
                    self.peek().span,
                    "chained comparison operators require parentheses",
                ));
            }
            self.advance();
            // Trailing binary operator continues across newline (§2.3).
            self.skip_newlines();
            let rhs = self.parse_pratt(prec - 1, in_header)?;
            let span = lhs.span.merge(rhs.span);
            lhs = Expr {
                kind: ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            };
            last_cmp = is_cmp;
        }
        Ok(lhs)
    }

    pub(super) fn peek_binary_op_level(&self) -> Option<(u8, BinaryOp)> {
        match &self.peek().kind {
            TokenKind::Star | TokenKind::Kw(Kw::Mul) => Some((5, BinaryOp::Mul)),
            TokenKind::Slash | TokenKind::Kw(Kw::Div) => Some((5, BinaryOp::Div)),
            TokenKind::Percent | TokenKind::Kw(Kw::Mod) => Some((5, BinaryOp::Mod)),
            TokenKind::Plus | TokenKind::Kw(Kw::Add) => Some((6, BinaryOp::Add)),
            TokenKind::Minus | TokenKind::Kw(Kw::Sub) => Some((6, BinaryOp::Sub)),
            TokenKind::Lt => Some((7, BinaryOp::Lt)),
            TokenKind::Le => Some((7, BinaryOp::Le)),
            TokenKind::Gt => Some((7, BinaryOp::Gt)),
            TokenKind::Ge => Some((7, BinaryOp::Ge)),
            TokenKind::EqEq | TokenKind::Kw(Kw::Is) => Some((8, BinaryOp::Eq)),
            TokenKind::BangEq | TokenKind::Kw(Kw::IsNot) => Some((8, BinaryOp::Ne)),
            TokenKind::Amp => Some((9, BinaryOp::TritAnd)),
            TokenKind::Caret | TokenKind::Kw(Kw::Xor) => Some((10, BinaryOp::TritXor)),
            TokenKind::Pipe => Some((11, BinaryOp::TritOr)),
            TokenKind::AmpAmp | TokenKind::Kw(Kw::And) => Some((12, BinaryOp::BoolAnd)),
            TokenKind::PipePipe | TokenKind::Kw(Kw::Or) => Some((13, BinaryOp::BoolOr)),
            _ => None,
        }
    }

    pub(super) fn parse_unary(&mut self, in_header: bool) -> Result<Expr, CompileError> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Minus => {
                self.advance();
                let inner = self.parse_unary(in_header)?;
                let span = tok.span.merge(inner.span);
                Ok(Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(inner),
                    },
                    span,
                })
            }
            TokenKind::Bang | TokenKind::Kw(Kw::Not) => {
                self.advance();
                let inner = self.parse_unary(in_header)?;
                let span = tok.span.merge(inner.span);
                Ok(Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::NotBool,
                        expr: Box::new(inner),
                    },
                    span,
                })
            }
            TokenKind::Tilde => {
                self.advance();
                let inner = self.parse_unary(in_header)?;
                let span = tok.span.merge(inner.span);
                Ok(Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::NotTrit,
                        expr: Box::new(inner),
                    },
                    span,
                })
            }
            TokenKind::Star => {
                self.advance();
                let inner = self.parse_unary(in_header)?;
                let span = tok.span.merge(inner.span);
                Ok(Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::Deref,
                        expr: Box::new(inner),
                    },
                    span,
                })
            }
            TokenKind::Kw(Kw::Move) => {
                self.advance();
                let inner = self.parse_unary(in_header)?;
                let span = tok.span.merge(inner.span);
                Ok(Expr {
                    kind: ExprKind::Move(Box::new(inner)),
                    span,
                })
            }
            _ => self.parse_atom(in_header),
        }
    }

    pub(super) fn parse_atom(&mut self, in_header: bool) -> Result<Expr, CompileError> {
        let tok = self.advance();
        let primary = match tok.kind {
            TokenKind::Ident(name) => {
                if !in_header && self.peek().kind == TokenKind::LBrace {
                    self.parse_struct_lit(vec![name], Vec::new(), tok.span)?
                } else {
                    Expr {
                        kind: ExprKind::Ident(name),
                        span: tok.span,
                    }
                }
            }
            TokenKind::Kw(Kw::Unsafe) => {
                self.skip_newlines();
                let block = self.parse_block()?;
                let span = tok.span.merge(block.span);
                Expr {
                    kind: ExprKind::UnsafeBlock(block),
                    span,
                }
            }
            TokenKind::IntLit(raw) => Expr {
                kind: ExprKind::IntLit(raw),
                span: tok.span,
            },
            TokenKind::TritLit { raw, single_trit } => Expr {
                kind: ExprKind::TritLit { raw, single_trit },
                span: tok.span,
            },
            TokenKind::FloatLit(raw) => Expr {
                kind: ExprKind::FloatLit(raw),
                span: tok.span,
            },
            TokenKind::StringLit(s) => Expr {
                kind: ExprKind::StringLit(s),
                span: tok.span,
            },
            TokenKind::StringInterpStart(head) => {
                let mut parts = Vec::new();
                if !head.is_empty() {
                    parts.push(StringInterpPart::Literal(head, tok.span));
                }
                let end_span = loop {
                    if matches!(
                        self.peek().kind,
                        TokenKind::StringInterpMid(_) | TokenKind::StringInterpEnd(_)
                    ) {
                        return Err(CompileError::new(
                            self.peek().span,
                            "empty string interpolation `${}`",
                        ));
                    }
                    let expr = self.parse_expr(false)?;
                    parts.push(StringInterpPart::Expr(expr));
                    match self.advance() {
                        Token {
                            kind: TokenKind::StringInterpMid(mid),
                            span,
                        } => {
                            if !mid.is_empty() {
                                parts.push(StringInterpPart::Literal(mid, span));
                            }
                        }
                        Token {
                            kind: TokenKind::StringInterpEnd(tail),
                            span,
                        } => {
                            if !tail.is_empty() {
                                parts.push(StringInterpPart::Literal(tail, span));
                            }
                            break span;
                        }
                        other => {
                            return Err(CompileError::new(
                                other.span,
                                "expected '}' to close string interpolation",
                            ));
                        }
                    }
                };
                Expr {
                    kind: ExprKind::StringInterp(parts),
                    span: tok.span.merge(end_span),
                }
            }
            TokenKind::Kw(Kw::True) => Expr {
                kind: ExprKind::BoolLit(true),
                span: tok.span,
            },
            TokenKind::Kw(Kw::False) => Expr {
                kind: ExprKind::BoolLit(false),
                span: tok.span,
            },
            TokenKind::Kw(Kw::Null) => Expr {
                kind: ExprKind::NullLit,
                span: tok.span,
            },
            TokenKind::Kw(Kw::If) => return self.parse_if_expr(tok.span),
            TokenKind::Kw(Kw::Match) => {
                self.pos -= 1;
                let m = self.parse_match()?;
                let span = m.span;
                return Ok(Expr {
                    kind: ExprKind::Match(Box::new(m)),
                    span,
                });
            }
            TokenKind::LParen => {
                let inner = self.parse_expr(false)?;
                let close = self.expect(TokenKind::RParen, "expected ')'")?;
                Expr {
                    kind: inner.kind,
                    span: tok.span.merge(close.span),
                }
            }
            TokenKind::LBracket => self.parse_vec_literal_or_repeat(tok.span)?,
            _ => {
                return Err(CompileError::new(
                    tok.span,
                    format!("unexpected token {:?} in expression", tok.kind),
                ));
            }
        };
        self.parse_postfix(primary, in_header)
    }

    pub(super) fn parse_vec_literal_or_repeat(
        &mut self,
        open_span: Span,
    ) -> Result<Expr, CompileError> {
        if self.peek().kind == TokenKind::RBracket {
            let close = self.advance();
            return Ok(Expr {
                kind: ExprKind::VecLit(Vec::new()),
                span: open_span.merge(close.span),
            });
        }
        let first = self.parse_expr(false)?;
        if self.peek().kind == TokenKind::Semi {
            self.advance();
            let count_tok = self.advance();
            let len = match count_tok.kind {
                TokenKind::IntLit(raw) => {
                    ConstLenExpr::Literal(raw.parse::<u32>().map_err(|_| {
                        CompileError::new(
                            count_tok.span,
                            "vector repeat length exceeds u32 capacity",
                        )
                    })?)
                }
                TokenKind::Ident(name) => ConstLenExpr::Param(name),
                _ => {
                    return Err(CompileError::new(
                        count_tok.span,
                        "expected non-negative integer repeat length or const generic parameter after ';'",
                    ));
                }
            };
            let close = self.expect(TokenKind::RBracket, "expected ']' closing repeat vector")?;
            return Ok(Expr {
                kind: ExprKind::VecRepeat {
                    value: Box::new(first),
                    len,
                    len_span: count_tok.span,
                },
                span: open_span.merge(close.span),
            });
        }
        let mut elems = vec![first];
        while self.peek().kind == TokenKind::Comma {
            self.advance();
            if self.peek().kind == TokenKind::RBracket {
                break;
            }
            elems.push(self.parse_expr(false)?);
        }
        let close = self.expect(TokenKind::RBracket, "expected ']' closing vector literal")?;
        Ok(Expr {
            kind: ExprKind::VecLit(elems),
            span: open_span.merge(close.span),
        })
    }

    pub(super) fn parse_atom_from_ident(
        &mut self,
        name: String,
        span: Span,
        in_header: bool,
    ) -> Result<Expr, CompileError> {
        let primary = if !in_header && self.peek().kind == TokenKind::LBrace {
            self.parse_struct_lit(vec![name], Vec::new(), span)?
        } else {
            Expr {
                kind: ExprKind::Ident(name),
                span,
            }
        };
        self.parse_postfix(primary, in_header)
    }

    pub(super) fn parse_struct_lit(
        &mut self,
        type_path: Vec<String>,
        generics: Vec<TypeArg>,
        start_span: Span,
    ) -> Result<Expr, CompileError> {
        let open = self.expect(TokenKind::LBrace, "expected '{'")?;
        let mut fields = Vec::new();
        self.skip_newlines();
        loop {
            match self.peek().kind {
                TokenKind::RBrace => {
                    let close = self.advance();
                    return Ok(Expr {
                        kind: ExprKind::StructLit {
                            type_path,
                            generics,
                            fields,
                        },
                        span: start_span.merge(close.span),
                    });
                }
                TokenKind::Eof => {
                    return Err(CompileError::new(open.span, "unclosed struct literal"));
                }
                _ => {
                    let (fname, fspan) = self.expect_ident("expected struct field name")?;
                    self.expect(TokenKind::Colon, "expected ':' after struct field name")?;
                    self.skip_newlines();
                    let val = self.parse_expr(false)?;
                    let entry_span = fspan.merge(val.span);
                    fields.push((fname, val, entry_span));
                }
            }
            self.consume_braced_sep("struct fields on the same line must be separated by ','")?;
        }
    }

    pub(super) fn parse_postfix(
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
                    let (member, mspan) = self.expect_ident("expected member name after '.'")?;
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

    pub(super) fn looks_like_generic_followed_by_dot(&self) -> bool {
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
                | TokenKind::Kw(Kw::Var)
                | TokenKind::Question => {}
                _ => return false,
            }
            idx += 1;
        }
        false
    }

    pub(super) fn looks_like_generic_call_or_member(&self, allow_lbrace: bool) -> bool {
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
                | TokenKind::Kw(Kw::Var)
                | TokenKind::Question => {}
                _ => return false,
            }
            idx += 1;
        }
        false
    }

    pub(super) fn try_parse_generic_args(&mut self, allow_lbrace: bool) -> Vec<TypeArg> {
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

    pub(super) fn parse_arg_list(&mut self) -> Result<(Vec<Expr>, Span), CompileError> {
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

    pub(super) fn parse_if_expr(&mut self, if_span: Span) -> Result<Expr, CompileError> {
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

pub(super) fn expr_to_type_path_and_generics(expr: &Expr) -> Option<(Vec<String>, Vec<TypeArg>)> {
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

pub(super) fn expr_to_assign_target(expr: Expr) -> Option<AssignTarget> {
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
                steps.push(AssignStep::Index(*index, cur_span));
                cur = *target;
            }
            _ => return None,
        }
    }
}

pub(super) fn assign_op(kind: &TokenKind) -> Option<AssignOp> {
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

pub(super) fn pattern_span(p: &Pattern) -> Span {
    match p {
        Pattern::Wildcard(s)
        | Pattern::BoolLit { span: s, .. }
        | Pattern::TritLit { span: s, .. }
        | Pattern::IntLit { span: s, .. }
        | Pattern::Name { span: s, .. }
        | Pattern::Path { span: s, .. } => *s,
    }
}

pub(super) fn stmt_span(s: &Stmt) -> Span {
    match s {
        Stmt::Binding(b) => b.span,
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
