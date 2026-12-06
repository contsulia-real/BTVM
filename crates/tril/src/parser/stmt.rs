//! Submodule extracted from parent module.

use super::*;

impl Parser {
    pub(super) fn parse_block(&mut self) -> Result<Block, CompileError> {
        let open = self.expect(TokenKind::LBrace, "expected '{'")?;
        let mut stmts = Vec::new();
        loop {
            while matches!(self.peek().kind, TokenKind::Newline | TokenKind::Semi) {
                self.advance();
            }
            if self.peek().kind == TokenKind::RBrace {
                let close = self.advance();
                return Ok(Block {
                    stmts,
                    span: open.span.merge(close.span),
                });
            }
            if self.peek().kind == TokenKind::Eof {
                return Err(CompileError::new(open.span, "unclosed '{' block"));
            }
            stmts.push(self.parse_stmt()?);
            if matches!(
                stmts.last(),
                Some(
                    Stmt::If { .. }
                        | Stmt::For { .. }
                        | Stmt::While { .. }
                        | Stmt::Loop { .. }
                        | Stmt::Unsafe { .. }
                        | Stmt::Asm(_)
                        | Stmt::LocalFunc(_)
                )
            ) {
                // Block statements self-terminate on '}'; optional ';' or newlines may follow.
                while matches!(self.peek().kind, TokenKind::Semi | TokenKind::Newline) {
                    self.advance();
                }
            } else {
                self.consume_stmt_sep()?;
            }
        }
    }

    pub(super) fn parse_stmt(&mut self) -> Result<Stmt, CompileError> {
        match self.peek().kind {
            TokenKind::Kw(Kw::Val | Kw::Var) if self.peek_at(1).kind == TokenKind::LParen => {
                self.parse_tuple_destruct()
            }
            TokenKind::Kw(Kw::Val | Kw::Var) => Ok(Stmt::Binding(self.parse_binding(false, None)?)),
            TokenKind::Ident(_) if self.peek_at(1).kind == TokenKind::Colon => {
                Ok(Stmt::Binding(self.parse_binding(false, None)?))
            }
            TokenKind::Kw(Kw::Func) => Ok(Stmt::LocalFunc(self.parse_func(false, false, None)?)),
            TokenKind::Kw(Kw::If) => self.parse_if_stmt(),
            TokenKind::Kw(Kw::For) => {
                let start = self.advance().span;
                let is_var = match self.peek().kind {
                    TokenKind::Kw(Kw::Var) => {
                        self.advance();
                        true
                    }
                    TokenKind::Kw(Kw::Val) => {
                        self.advance();
                        false
                    }
                    _ => false,
                };
                let (var_name, tuple_names) = if self.peek().kind == TokenKind::LParen {
                    let names = self.parse_tuple_binding_names()?;
                    (String::new(), names)
                } else {
                    let (name, _) = self.expect_ident("expected loop variable")?;
                    (name, Vec::new())
                };
                self.expect(TokenKind::Kw(Kw::In), "expected 'in'")?;
                let iter = self.parse_expr(true)?;
                self.skip_newlines();
                let body = self.parse_block()?;
                let span = start.merge(body.span);
                Ok(Stmt::For {
                    is_var,
                    var_name,
                    tuple_names,
                    iter,
                    body,
                    span,
                })
            }
            TokenKind::Kw(Kw::While) => self.parse_while_stmt(),
            TokenKind::Kw(Kw::Loop) => self.parse_loop_stmt(),
            TokenKind::Kw(Kw::Unsafe) => {
                let u_tok = self.advance();
                self.skip_newlines();
                let body = self.parse_block()?;
                let span = u_tok.span.merge(body.span);
                Ok(Stmt::Unsafe { body, span })
            }
            TokenKind::Kw(Kw::Asm) => {
                let a_tok = self.advance();
                match self.peek().kind.clone() {
                    TokenKind::AsmBody(raw) => {
                        let b_tok = self.advance();
                        Ok(Stmt::Asm(AsmBlock {
                            raw,
                            span: a_tok.span.merge(b_tok.span),
                        }))
                    }
                    _ => Err(CompileError::new(
                        self.peek().span,
                        "expected '{ ... }' block after `asm`",
                    )),
                }
            }
            TokenKind::Kw(Kw::Break) => Ok(Stmt::Break(self.advance().span)),
            TokenKind::Kw(Kw::Continue) => Ok(Stmt::Continue(self.advance().span)),
            TokenKind::Kw(Kw::Return) => self.parse_return_stmt(),
            TokenKind::Kw(Kw::Match) => Ok(Stmt::Match(self.parse_match()?)),
            _ => {
                let expr = self.parse_expr(false)?;
                let start_span = expr.span;
                if let Some(op) = assign_op(&self.peek().kind) {
                    let target = expr_to_assign_target(expr).ok_or_else(|| {
                        CompileError::new(
                            start_span,
                            "assignments must target a variable or field path and cannot be nested",
                        )
                    })?;
                    self.advance();
                    if self.peek().kind == TokenKind::Newline {
                        return Err(CompileError::new(
                            self.peek().span,
                            "expected value after assignment operator",
                        ));
                    }
                    let value = self.parse_expr(false)?;
                    let span = target.span.merge(value.span);
                    Ok(Stmt::Assign {
                        target,
                        op,
                        value,
                        span,
                    })
                } else {
                    let span = expr.span;
                    Ok(Stmt::Expr { expr, span })
                }
            }
        }
    }

    pub(super) fn parse_if_stmt(&mut self) -> Result<Stmt, CompileError> {
        let if_tok = self.expect(TokenKind::Kw(Kw::If), "expected 'if'")?;
        let cond = self.parse_expr(true)?;
        self.skip_newlines();
        let then_block = self.parse_block()?;
        let mut end_span = then_block.span;
        let else_branch = if self.peek().kind == TokenKind::Kw(Kw::Else) {
            self.advance();
            self.skip_newlines();
            if self.peek().kind == TokenKind::Kw(Kw::If) {
                let elif = self.parse_if_stmt()?;
                end_span = match &elif {
                    Stmt::If { span, .. } => *span,
                    _ => unreachable!(),
                };
                Some(ElseBranch::ElseIf(Box::new(elif)))
            } else {
                let b = self.parse_block()?;
                end_span = b.span;
                Some(ElseBranch::Block(b))
            }
        } else {
            None
        };
        Ok(Stmt::If {
            cond,
            then_block,
            else_branch,
            span: if_tok.span.merge(end_span),
        })
    }

    pub(super) fn parse_while_stmt(&mut self) -> Result<Stmt, CompileError> {
        let w_tok = self.expect(TokenKind::Kw(Kw::While), "expected 'while'")?;
        let cond = self.parse_expr(true)?;
        self.skip_newlines();
        let body = self.parse_block()?;
        let span = w_tok.span.merge(body.span);
        Ok(Stmt::While { cond, body, span })
    }

    pub(super) fn parse_loop_stmt(&mut self) -> Result<Stmt, CompileError> {
        let l_tok = self.expect(TokenKind::Kw(Kw::Loop), "expected 'loop'")?;
        self.skip_newlines();
        let body = self.parse_block()?;
        let span = l_tok.span.merge(body.span);
        Ok(Stmt::Loop { body, span })
    }

    pub(super) fn parse_return_stmt(&mut self) -> Result<Stmt, CompileError> {
        let r_tok = self.expect(TokenKind::Kw(Kw::Return), "expected 'return'")?;
        let value = if matches!(
            self.peek().kind,
            TokenKind::Newline | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
        ) {
            None
        } else {
            Some(self.parse_expr(false)?)
        };
        let span = value
            .as_ref()
            .map_or(r_tok.span, |e| r_tok.span.merge(e.span));
        Ok(Stmt::Return { value, span })
    }

    pub(super) fn parse_match(&mut self) -> Result<MatchNode, CompileError> {
        let m_tok = self.expect(TokenKind::Kw(Kw::Match), "expected 'match'")?;
        let scrutinee = self.parse_expr(true)?;
        self.skip_newlines();
        self.expect(TokenKind::LBrace, "expected '{' after match expression")?;
        let mut arms = Vec::new();
        loop {
            while matches!(self.peek().kind, TokenKind::Newline | TokenKind::Comma) {
                self.advance();
            }
            if self.peek().kind == TokenKind::RBrace {
                let close = self.advance();
                return Ok(MatchNode {
                    scrutinee,
                    arms,
                    span: m_tok.span.merge(close.span),
                });
            }
            let arm = self.parse_match_arm()?;
            arms.push(arm);
            match self.peek().kind {
                TokenKind::Comma | TokenKind::Newline => {
                    self.advance();
                }
                TokenKind::RBrace => {}
                _ => {
                    return Err(CompileError::new(
                        self.peek().span,
                        "match arms on the same line must be separated by ','",
                    ));
                }
            }
        }
    }

    pub(super) fn parse_match_arm(&mut self) -> Result<MatchArm, CompileError> {
        let pat = self.parse_pattern()?;
        let pat_span = pattern_span(&pat);
        self.expect(TokenKind::Arrow, "expected '->' in match arm")?;
        let (body, body_span) = if self.peek().kind == TokenKind::LBrace {
            let b = self.parse_block()?;
            let s = b.span;
            (MatchBody::Block(b), s)
        } else if matches!(
            self.peek().kind,
            TokenKind::Kw(Kw::Return | Kw::Break | Kw::Continue)
        ) {
            let stmt = self.parse_stmt()?;
            let s = stmt_span(&stmt);
            (
                MatchBody::Block(Block {
                    stmts: vec![stmt],
                    span: s,
                }),
                s,
            )
        } else {
            let e = self.parse_expr(false)?;
            let es = e.span;
            if let Some(op) = assign_op(&self.peek().kind) {
                let target = expr_to_assign_target(e).ok_or_else(|| {
                    CompileError::new(es, "invalid assignment target in match arm")
                })?;
                self.advance();
                if self.peek().kind == TokenKind::Newline {
                    return Err(CompileError::new(
                        self.peek().span,
                        "expected value after assignment operator",
                    ));
                }
                let value = self.parse_expr(false)?;
                let s = target.span.merge(value.span);
                let stmt = Stmt::Assign {
                    target,
                    op,
                    value,
                    span: s,
                };
                (
                    MatchBody::Block(Block {
                        stmts: vec![stmt],
                        span: s,
                    }),
                    s,
                )
            } else {
                (MatchBody::Expr(e), es)
            }
        };
        Ok(MatchArm {
            pattern: pat,
            body,
            span: pat_span.merge(body_span),
        })
    }

    pub(super) fn parse_pattern(&mut self) -> Result<Pattern, CompileError> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Ident(name) if name == "_" => Ok(Pattern::Wildcard(tok.span)),
            TokenKind::Ident(name) => {
                if self.peek().kind == TokenKind::Dot
                    || (self.peek().kind == TokenKind::Lt
                        && self.looks_like_generic_followed_by_dot())
                    || matches!(name.as_str(), "Ok" | "Err")
                        && self.peek().kind == TokenKind::LParen
                {
                    let mut path = vec![name];
                    let mut end_span = tok.span;
                    while self.peek().kind == TokenKind::Dot {
                        self.advance();
                        let (seg, sspan) =
                            self.expect_ident("expected identifier after '.' in pattern")?;
                        path.push(seg);
                        end_span = sspan;
                    }
                    let generics = if self.looks_like_generic_followed_by_dot() {
                        let gs = self.try_parse_generic_args(false);
                        let g_end = self.tokens[self.pos - 1].span;
                        self.expect(TokenKind::Dot, "expected '.' after pattern type arguments")?;
                        let (vseg, vspan) =
                            self.expect_ident("expected variant name after '.' in pattern")?;
                        path.push(vseg);
                        end_span = g_end.merge(vspan);
                        gs
                    } else {
                        Vec::new()
                    };
                    let mut bindings = Vec::new();
                    let mut has_parens = false;
                    if self.peek().kind == TokenKind::LParen {
                        has_parens = true;
                        self.advance();
                        while self.peek().kind != TokenKind::RParen {
                            let btok = self.advance();
                            match btok.kind {
                                TokenKind::Ident(bname) if bname == "_" => {
                                    bindings.push(PatternBinding::Wildcard(btok.span));
                                }
                                TokenKind::Ident(bname) => {
                                    bindings.push(PatternBinding::Ident(bname, btok.span));
                                }
                                _ => {
                                    return Err(CompileError::new(
                                        btok.span,
                                        "expected identifier or '_' in enum variant pattern",
                                    ));
                                }
                            }
                            if self.peek().kind == TokenKind::Comma {
                                self.advance();
                            } else {
                                break;
                            }
                        }
                        end_span = self
                            .expect(TokenKind::RParen, "expected ')' closing variant pattern")?
                            .span;
                    }
                    Ok(Pattern::Path {
                        path,
                        generics,
                        bindings,
                        has_parens,
                        span: tok.span.merge(end_span),
                    })
                } else {
                    Ok(Pattern::Name {
                        name,
                        span: tok.span,
                    })
                }
            }
            TokenKind::Kw(Kw::True) => Ok(Pattern::BoolLit {
                value: true,
                span: tok.span,
            }),
            TokenKind::Kw(Kw::False) => Ok(Pattern::BoolLit {
                value: false,
                span: tok.span,
            }),
            TokenKind::TritLit { raw, single_trit } => Ok(Pattern::TritLit {
                raw,
                single_trit,
                span: tok.span,
            }),
            TokenKind::IntLit(raw) => Ok(Pattern::IntLit {
                negative: false,
                raw,
                span: tok.span,
            }),
            TokenKind::Minus => {
                let next = self.advance();
                match next.kind {
                    TokenKind::IntLit(raw) => Ok(Pattern::IntLit {
                        negative: true,
                        raw,
                        span: tok.span.merge(next.span),
                    }),
                    _ => Err(CompileError::new(
                        tok.span,
                        "expected integer literal after '-' in pattern",
                    )),
                }
            }
            _ => Err(CompileError::new(tok.span, "invalid match pattern")),
        }
    }

    pub(super) fn parse_tuple_binding_names(
        &mut self,
    ) -> Result<Vec<Option<String>>, CompileError> {
        let open = self.expect(TokenKind::LParen, "expected '(' for tuple destructuring")?;
        let mut names = Vec::new();
        while self.peek().kind != TokenKind::RParen {
            let (ident, _) = self.expect_ident("expected binding name or '_' in tuple pattern")?;
            if ident == "_" {
                names.push(None);
            } else {
                names.push(Some(ident));
            }
            if self.peek().kind == TokenKind::Comma {
                self.advance();
                continue;
            }
            break;
        }
        let close = self.expect(TokenKind::RParen, "expected ')' closing tuple pattern")?;
        if names.is_empty() {
            return Err(CompileError::new(
                open.span.merge(close.span),
                "empty tuple destructuring pattern is not allowed",
            ));
        }
        Ok(names)
    }

    pub(super) fn parse_tuple_destruct(&mut self) -> Result<Stmt, CompileError> {
        let kw_tok = self.advance();
        let mutability = match kw_tok.kind {
            TokenKind::Kw(Kw::Var) => Mutability::Var,
            _ => Mutability::Val,
        };
        let names = self.parse_tuple_binding_names()?;
        self.expect(TokenKind::Eq, "expected '=' in tuple destructuring binding")?;
        let init = self.parse_expr(false)?;
        let span = kw_tok.span.merge(init.span);
        Ok(Stmt::TupleDestruct {
            mutability,
            names,
            init,
            span,
        })
    }
}
