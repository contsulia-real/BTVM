//! LL + Pratt parser for Tril v0.1 (§2.3–§2.6).

use crate::ast::*;
use crate::diag::CompileError;
use crate::lexer::{Kw, Token, TokenKind};
use crate::span::Span;

pub fn parse(tokens: Vec<Token>) -> Result<Program, CompileError> {
    let mut parser = Parser { tokens, pos: 0 };
    parser.parse_program()
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos.min(self.tokens.len() - 1)]
    }

    fn peek_at(&self, offset: usize) -> &Token {
        &self.tokens[(self.pos + offset).min(self.tokens.len() - 1)]
    }

    fn advance(&mut self) -> Token {
        let tok = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn skip_newlines(&mut self) {
        while self.peek().kind == TokenKind::Newline {
            self.advance();
        }
    }

    fn consume_braced_sep(&mut self, msg: &str) -> Result<(), CompileError> {
        match self.peek().kind {
            TokenKind::Comma => {
                self.advance();
                self.skip_newlines();
                Ok(())
            }
            TokenKind::Newline => {
                self.skip_newlines();
                Ok(())
            }
            TokenKind::RBrace => Ok(()),
            _ => Err(CompileError::new(self.peek().span, msg)),
        }
    }

    fn consume_stmt_sep(&mut self) -> Result<(), CompileError> {
        let mut saw_sep = false;
        while matches!(self.peek().kind, TokenKind::Semi | TokenKind::Newline) {
            saw_sep = true;
            self.advance();
        }
        if saw_sep || matches!(self.peek().kind, TokenKind::RBrace | TokenKind::Eof) {
            Ok(())
        } else {
            Err(CompileError::new(
                self.peek().span,
                "expected newline, ';', or '}' after statement",
            ))
        }
    }

    fn expect(&mut self, kind: TokenKind, msg: &str) -> Result<Token, CompileError> {
        if self.peek().kind == kind {
            Ok(self.advance())
        } else {
            Err(CompileError::new(self.peek().span, msg))
        }
    }

    fn expect_ident(&mut self, msg: &str) -> Result<(String, Span), CompileError> {
        match &self.peek().kind {
            TokenKind::Ident(_) => {
                let tok = self.advance();
                let TokenKind::Ident(name) = tok.kind else {
                    unreachable!();
                };
                Ok((name, tok.span))
            }
            _ => Err(CompileError::new(self.peek().span, msg)),
        }
    }

    fn parse_program(&mut self) -> Result<Program, CompileError> {
        let mut items = Vec::new();
        loop {
            while matches!(self.peek().kind, TokenKind::Newline | TokenKind::Semi) {
                self.advance();
            }
            if self.peek().kind == TokenKind::Eof {
                break;
            }
            match self.peek().kind {
                TokenKind::Kw(Kw::Struct) => items.push(TopItem::Struct(self.parse_struct()?)),
                TokenKind::Kw(Kw::Enum) => items.push(TopItem::Enum(self.parse_enum()?)),
                TokenKind::Kw(Kw::Func) => items.push(TopItem::Func(self.parse_func(true)?)),
                TokenKind::Kw(Kw::Val) | TokenKind::Kw(Kw::Var) => {
                    items.push(TopItem::Binding(self.parse_binding()?));
                    self.consume_stmt_sep()?;
                }
                _ => {
                    return Err(CompileError::new(
                        self.peek().span,
                        "expected top-level `struct`, `enum`, `func`, `val`, or `var` declaration",
                    ));
                }
            }
        }
        Ok(Program { items })
    }

    fn parse_type(&mut self) -> Result<TypeRef, CompileError> {
        let (name, start_span) = self.expect_ident("expected type name")?;
        let mut end_span = start_span;
        let mut generics = Vec::new();
        if self.peek().kind == TokenKind::Lt {
            self.advance();
            loop {
                generics.push(self.parse_type_arg()?);
                if self.peek().kind == TokenKind::Comma {
                    self.advance();
                    continue;
                }
                break;
            }
            let gt = self.expect(TokenKind::Gt, "expected '>' closing generic type arguments")?;
            end_span = gt.span;
        }
        let nullable = if self.peek().kind == TokenKind::Question {
            end_span = self.advance().span;
            true
        } else {
            false
        };
        Ok(TypeRef {
            name,
            generics,
            nullable,
            span: start_span.merge(end_span),
        })
    }

    fn parse_type_arg(&mut self) -> Result<TypeArg, CompileError> {
        match &self.peek().kind {
            TokenKind::IntLit(_) => {
                let tok = self.advance();
                let TokenKind::IntLit(raw) = tok.kind else {
                    unreachable!();
                };
                let n = raw.parse::<u32>().map_err(|_| {
                    CompileError::new(tok.span, "const generic integer length out of range")
                })?;
                Ok(TypeArg::ConstInt(n, tok.span))
            }
            TokenKind::Minus => Err(CompileError::new(
                self.peek().span,
                "vector length must be a non-negative integer",
            )),
            _ => Ok(TypeArg::Type(self.parse_type()?)),
        }
    }

    fn parse_field_decl(&mut self) -> Result<FieldDecl, CompileError> {
        let kw_tok = self.advance();
        let mutability = match kw_tok.kind {
            TokenKind::Kw(Kw::Val) => Mutability::Val,
            TokenKind::Kw(Kw::Var) => Mutability::Var,
            _ => {
                return Err(CompileError::new(
                    kw_tok.span,
                    "struct and enum fields must explicitly specify `val` or `var`",
                ));
            }
        };
        let (name, _) = self.expect_ident("expected field name")?;
        self.expect(TokenKind::Colon, "expected ':' before field type")?;
        let ty = self.parse_type()?;
        let span = kw_tok.span.merge(ty.span);
        Ok(FieldDecl {
            mutability,
            name,
            ty,
            span,
        })
    }

    fn parse_struct(&mut self) -> Result<StructDecl, CompileError> {
        let st_tok = self.expect(TokenKind::Kw(Kw::Struct), "expected 'struct'")?;
        let (name, _) = self.expect_ident("expected struct name")?;
        self.skip_newlines();
        let open = self.expect(TokenKind::LBrace, "expected '{' after struct name")?;
        let mut fields = Vec::new();
        let mut methods = Vec::new();
        self.skip_newlines();
        loop {
            match self.peek().kind {
                TokenKind::RBrace => {
                    let close = self.advance();
                    return Ok(StructDecl {
                        name,
                        fields,
                        methods,
                        span: st_tok.span.merge(close.span),
                    });
                }
                TokenKind::Eof => {
                    return Err(CompileError::new(
                        open.span,
                        "unclosed 'struct' declaration",
                    ));
                }
                TokenKind::Kw(Kw::Func) => {
                    methods.push(self.parse_func(false)?);
                }
                TokenKind::Kw(Kw::Val | Kw::Var) => {
                    fields.push(self.parse_field_decl()?);
                }
                _ => {
                    return Err(CompileError::new(
                        self.peek().span,
                        "expected field (`val`/`var`) or method (`func`) in struct",
                    ));
                }
            }
            self.consume_braced_sep("struct entries on the same line must be separated by ','")?;
        }
    }

    fn parse_enum(&mut self) -> Result<EnumDecl, CompileError> {
        let en_tok = self.expect(TokenKind::Kw(Kw::Enum), "expected 'enum'")?;
        let (name, _) = self.expect_ident("expected enum name")?;
        self.skip_newlines();
        let open = self.expect(TokenKind::LBrace, "expected '{' after enum name")?;
        let mut variants = Vec::new();
        self.skip_newlines();
        loop {
            match self.peek().kind {
                TokenKind::RBrace => {
                    let close = self.advance();
                    return Ok(EnumDecl {
                        name,
                        variants,
                        span: en_tok.span.merge(close.span),
                    });
                }
                TokenKind::Eof => {
                    return Err(CompileError::new(open.span, "unclosed 'enum' declaration"));
                }
                TokenKind::Ident(_) => {
                    let (vname, vspan) = self.expect_ident("expected variant name")?;
                    let mut end_span = vspan;
                    let mut vfields = Vec::new();
                    if self.peek().kind == TokenKind::LParen {
                        self.advance();
                        while self.peek().kind != TokenKind::RParen {
                            vfields.push(self.parse_field_decl()?);
                            if self.peek().kind == TokenKind::Comma {
                                self.advance();
                            } else {
                                break;
                            }
                        }
                        let close =
                            self.expect(TokenKind::RParen, "expected ')' after variant fields")?;
                        if vfields.is_empty() {
                            return Err(CompileError::new(
                                close.span,
                                "unit enum variant must omit '()'",
                            ));
                        }
                        end_span = close.span;
                    }
                    variants.push(EnumVariantDecl {
                        name: vname,
                        fields: vfields,
                        span: vspan.merge(end_span),
                    });
                }
                _ => {
                    return Err(CompileError::new(
                        self.peek().span,
                        "expected enum variant name",
                    ));
                }
            }
            self.consume_braced_sep("enum variants on the same line must be separated by ','")?;
        }
    }

    fn parse_func(&mut self, allow_receiver: bool) -> Result<FuncDecl, CompileError> {
        let fn_tok = self.expect(TokenKind::Kw(Kw::Func), "expected 'func'")?;
        let (first_name, first_span) = self.expect_ident("expected function name")?;
        let (receiver, name) = if self.peek().kind == TokenKind::Dot {
            if !allow_receiver {
                return Err(CompileError::new(
                    self.peek().span,
                    "embedded struct methods cannot specify an explicit receiver type",
                ));
            }
            self.advance();
            let (mname, _) = self.expect_ident("expected extension method name")?;
            (Some(first_name), mname)
        } else {
            let _ = first_span;
            (None, first_name)
        };
        self.expect(TokenKind::LParen, "expected '(' after function name")?;
        let mut self_param = None;
        match &self.peek().kind {
            TokenKind::Ident(s) if s == "self" => {
                let tok = self.advance();
                if self.peek().kind == TokenKind::Colon {
                    return Err(CompileError::new(
                        tok.span,
                        "method receiver `self` must omit explicit `: Type`",
                    ));
                }
                self_param = Some(SelfParam::Val);
            }
            TokenKind::Kw(Kw::Var) if matches!(&self.peek_at(1).kind, TokenKind::Ident(s) if s == "self") =>
            {
                self.advance();
                let stok = self.advance();
                if self.peek().kind == TokenKind::Colon {
                    return Err(CompileError::new(
                        stok.span,
                        "method receiver `var self` must omit explicit `: Type`",
                    ));
                }
                self_param = Some(SelfParam::Var);
            }
            TokenKind::Kw(Kw::Val) if matches!(&self.peek_at(1).kind, TokenKind::Ident(s) if s == "self") =>
            {
                return Err(CompileError::new(
                    self.peek().span,
                    "method receivers default to `self`; omit `val` or use `var self`",
                ));
            }
            _ => {}
        }
        if self_param.is_some() {
            if self.peek().kind == TokenKind::Comma {
                self.advance();
            } else if self.peek().kind != TokenKind::RParen {
                return Err(CompileError::new(
                    self.peek().span,
                    "expected ',' or ')' after `self` parameter",
                ));
            }
        }
        let mut params = Vec::new();
        while self.peek().kind != TokenKind::RParen {
            let p_start = self.peek().span;
            let is_var = match self.peek().kind {
                TokenKind::Kw(Kw::Var) => {
                    self.advance();
                    true
                }
                TokenKind::Kw(Kw::Val) => {
                    return Err(CompileError::new(
                        self.peek().span,
                        "function parameters default to `val`; omit `val` or use `var`",
                    ));
                }
                _ => false,
            };
            let (pname, _) = self.expect_ident("expected parameter name")?;
            self.expect(TokenKind::Colon, "expected ':' before parameter type")?;
            let pty = self.parse_type()?;
            let span = p_start.merge(pty.span);
            params.push(Param {
                is_var,
                name: pname,
                ty: pty,
                span,
            });
            if self.peek().kind == TokenKind::Comma {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(TokenKind::RParen, "expected ')' after parameters")?;
        self.expect(TokenKind::Arrow, "expected '->' before return type")?;
        let return_type = self.parse_type()?;
        self.skip_newlines();
        let body = self.parse_block()?;
        let span = fn_tok.span.merge(body.span);
        Ok(FuncDecl {
            self_param,
            name,
            receiver,
            params,
            return_type,
            body,
            span,
        })
    }

    fn parse_binding(&mut self) -> Result<BindingStmt, CompileError> {
        let kw_tok = self.advance();
        let mutability = match kw_tok.kind {
            TokenKind::Kw(Kw::Val) => Mutability::Val,
            TokenKind::Kw(Kw::Var) => Mutability::Var,
            _ => unreachable!(),
        };
        let (name, name_span) = self.expect_ident("expected variable name")?;
        let mut end_span = name_span;
        let ty = if self.peek().kind == TokenKind::Colon {
            self.advance();
            let t = self.parse_type()?;
            end_span = t.span;
            Some(t)
        } else {
            None
        };
        let init = if self.peek().kind == TokenKind::Eq {
            self.advance();
            if self.peek().kind == TokenKind::Newline {
                return Err(CompileError::new(
                    self.peek().span,
                    "expected initializer expression after '='",
                ));
            }
            let e = self.parse_expr(false)?;
            end_span = e.span;
            Some(e)
        } else {
            None
        };
        Ok(BindingStmt {
            mutability,
            name,
            ty,
            init,
            span: kw_tok.span.merge(end_span),
        })
    }

    fn parse_block(&mut self) -> Result<Block, CompileError> {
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
                Some(Stmt::If { .. } | Stmt::While { .. } | Stmt::Loop { .. } | Stmt::LocalFunc(_))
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

    fn parse_stmt(&mut self) -> Result<Stmt, CompileError> {
        match self.peek().kind {
            TokenKind::Kw(Kw::Val) | TokenKind::Kw(Kw::Var) => {
                Ok(Stmt::Binding(self.parse_binding()?))
            }
            TokenKind::Kw(Kw::Func) => Ok(Stmt::LocalFunc(self.parse_func(false)?)),
            TokenKind::Kw(Kw::If) => self.parse_if_stmt(),
            TokenKind::Kw(Kw::While) => self.parse_while_stmt(),
            TokenKind::Kw(Kw::Loop) => self.parse_loop_stmt(),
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

    fn parse_if_stmt(&mut self) -> Result<Stmt, CompileError> {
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

    fn parse_while_stmt(&mut self) -> Result<Stmt, CompileError> {
        let w_tok = self.expect(TokenKind::Kw(Kw::While), "expected 'while'")?;
        let cond = self.parse_expr(true)?;
        self.skip_newlines();
        let body = self.parse_block()?;
        let span = w_tok.span.merge(body.span);
        Ok(Stmt::While { cond, body, span })
    }

    fn parse_loop_stmt(&mut self) -> Result<Stmt, CompileError> {
        let l_tok = self.expect(TokenKind::Kw(Kw::Loop), "expected 'loop'")?;
        self.skip_newlines();
        let body = self.parse_block()?;
        let span = l_tok.span.merge(body.span);
        Ok(Stmt::Loop { body, span })
    }

    fn parse_return_stmt(&mut self) -> Result<Stmt, CompileError> {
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

    fn parse_match(&mut self) -> Result<MatchNode, CompileError> {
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

    fn parse_match_arm(&mut self) -> Result<MatchArm, CompileError> {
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

    fn parse_pattern(&mut self) -> Result<Pattern, CompileError> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Ident(name) if name == "_" => Ok(Pattern::Wildcard(tok.span)),
            TokenKind::Ident(name) => {
                if self.peek().kind == TokenKind::Dot {
                    self.advance();
                    let (variant, vspan) =
                        self.expect_ident("expected enum variant name after '.'")?;
                    let mut end_span = vspan;
                    let mut bindings = Vec::new();
                    if self.peek().kind == TokenKind::LParen {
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
                    Ok(Pattern::EnumVariant {
                        enum_name: name,
                        variant,
                        bindings,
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

    // -------------------------------------------------------------------------
    // Expression parser: LL + Pratt + §2.5 PrefixCall / InfixCall disambiguation
    // -------------------------------------------------------------------------

    fn parse_expr(&mut self, in_header: bool) -> Result<Expr, CompileError> {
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
                        && self.looks_like_generic_call_or_member())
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

    fn starts_atom(&self) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Ident(_)
                | TokenKind::IntLit(_)
                | TokenKind::TritLit { .. }
                | TokenKind::FloatLit(_)
                | TokenKind::StringLit(_)
                | TokenKind::Kw(Kw::True | Kw::False | Kw::Null)
                | TokenKind::LParen
                | TokenKind::LBracket
        )
    }

    fn looks_like_vec_literal(&self) -> bool {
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

    fn ensure_no_paren_call_terminated(&self) -> Result<(), CompileError> {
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

    fn parse_pratt(&mut self, max_prec: u8, in_header: bool) -> Result<Expr, CompileError> {
        let lhs = self.parse_unary(in_header)?;
        self.parse_pratt_from(lhs, max_prec, in_header)
    }

    fn parse_pratt_from(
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

    fn peek_binary_op_level(&self) -> Option<(u8, BinaryOp)> {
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

    fn parse_unary(&mut self, in_header: bool) -> Result<Expr, CompileError> {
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
            _ => self.parse_atom(in_header),
        }
    }

    fn parse_atom(&mut self, in_header: bool) -> Result<Expr, CompileError> {
        let tok = self.advance();
        let primary = match tok.kind {
            TokenKind::Ident(name) => {
                if !in_header && self.peek().kind == TokenKind::LBrace {
                    self.parse_struct_lit(name, tok.span)?
                } else {
                    Expr {
                        kind: ExprKind::Ident(name),
                        span: tok.span,
                    }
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
        self.parse_postfix(primary)
    }

    fn parse_vec_literal_or_repeat(&mut self, open_span: Span) -> Result<Expr, CompileError> {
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
                TokenKind::IntLit(raw) => raw.parse::<u32>().map_err(|_| {
                    CompileError::new(count_tok.span, "vector repeat length exceeds u32 capacity")
                })?,
                _ => {
                    return Err(CompileError::new(
                        count_tok.span,
                        "expected non-negative integer repeat length after ';'",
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

    fn parse_atom_from_ident(
        &mut self,
        name: String,
        span: Span,
        in_header: bool,
    ) -> Result<Expr, CompileError> {
        let primary = if !in_header && self.peek().kind == TokenKind::LBrace {
            self.parse_struct_lit(name, span)?
        } else {
            Expr {
                kind: ExprKind::Ident(name),
                span,
            }
        };
        self.parse_postfix(primary)
    }

    fn parse_struct_lit(
        &mut self,
        type_name: String,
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
                        kind: ExprKind::StructLit { type_name, fields },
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

    fn parse_postfix(&mut self, mut expr: Expr) -> Result<Expr, CompileError> {
        loop {
            match self.peek().kind {
                TokenKind::Dot => {
                    self.advance();
                    let (member, mspan) = self.expect_ident("expected member name after '.'")?;
                    let generics = self.try_parse_generic_args();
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
                TokenKind::Lt if self.looks_like_generic_call_or_member() => {
                    let generics = self.try_parse_generic_args();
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
                    } else {
                        return Err(CompileError::new(
                            self.peek().span,
                            "expected '(' after generic call arguments",
                        ));
                    }
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn looks_like_generic_call_or_member(&self) -> bool {
        if self.peek().kind != TokenKind::Lt {
            return false;
        }
        let mut depth = 0usize;
        let mut idx = self.pos;
        while idx < self.tokens.len() {
            match self.tokens[idx].kind {
                TokenKind::Lt => depth += 1,
                TokenKind::Gt => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let after = self.tokens.get(idx + 1).map(|t| &t.kind);
                        return matches!(after, Some(TokenKind::LParen | TokenKind::Dot));
                    }
                }
                TokenKind::Semi | TokenKind::Newline | TokenKind::LBrace | TokenKind::Eof => {
                    return false;
                }
                _ => {}
            }
            idx += 1;
        }
        false
    }

    fn try_parse_generic_args(&mut self) -> Vec<TypeArg> {
        if !self.looks_like_generic_call_or_member() {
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

    fn parse_arg_list(&mut self) -> Result<(Vec<Expr>, Span), CompileError> {
        self.expect(TokenKind::LParen, "expected '('")?;
        let mut args = Vec::new();
        while self.peek().kind != TokenKind::RParen {
            args.push(self.parse_expr(false)?);
            if self.peek().kind == TokenKind::Comma {
                self.advance();
            } else {
                break;
            }
        }
        let close = self.expect(TokenKind::RParen, "expected ')'")?;
        Ok((args, close.span))
    }

    fn parse_if_expr(&mut self, if_span: Span) -> Result<Expr, CompileError> {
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

fn expr_to_assign_target(expr: Expr) -> Option<AssignTarget> {
    let span = expr.span;
    let mut steps = Vec::new();
    let mut cur = expr;
    loop {
        let cur_span = cur.span;
        match cur.kind {
            ExprKind::Ident(base) => {
                steps.reverse();
                return Some(AssignTarget { base, steps, span });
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

fn assign_op(kind: &TokenKind) -> Option<AssignOp> {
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

fn pattern_span(p: &Pattern) -> Span {
    match p {
        Pattern::Wildcard(s)
        | Pattern::BoolLit { span: s, .. }
        | Pattern::TritLit { span: s, .. }
        | Pattern::IntLit { span: s, .. }
        | Pattern::Name { span: s, .. }
        | Pattern::EnumVariant { span: s, .. } => *s,
    }
}

fn stmt_span(s: &Stmt) -> Span {
    match s {
        Stmt::Binding(b) => b.span,
        Stmt::LocalFunc(f) => f.span,
        Stmt::Assign { span, .. }
        | Stmt::If { span, .. }
        | Stmt::While { span, .. }
        | Stmt::Loop { span, .. }
        | Stmt::Break(span)
        | Stmt::Continue(span)
        | Stmt::Return { span, .. }
        | Stmt::Expr { span, .. } => *span,
        Stmt::Match(m) => m.span,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::tokenize;

    fn parse_expr_str(s: &str) -> Result<Expr, CompileError> {
        let prog = parse(tokenize(&format!("func main() -> i27 {{ return {s} }}"))?)?;
        let TopItem::Func(f) = &prog.items[0] else {
            unreachable!();
        };
        let Stmt::Return { value: Some(e), .. } = &f.body.stmts[0] else {
            unreachable!();
        };
        Ok(e.clone())
    }

    #[test]
    fn disambiguates_all_eight_call_shapes_without_symbols() {
        assert!(matches!(
            parse_expr_str("f(x)").unwrap().kind,
            ExprKind::Call { .. }
        ));
        assert!(matches!(
            parse_expr_str("f (x)").unwrap().kind,
            ExprKind::Call { .. }
        ));
        assert!(matches!(
            parse_expr_str("f x").unwrap().kind,
            ExprKind::PrefixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("f env.arg(0)").unwrap().kind,
            ExprKind::PrefixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("f values[0]").unwrap().kind,
            ExprKind::PrefixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("a b c").unwrap().kind,
            ExprKind::InfixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("a b(c)").unwrap().kind,
            ExprKind::InfixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("rect move_x (-5)").unwrap().kind,
            ExprKind::InfixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("f(g(x))").unwrap().kind,
            ExprKind::Call { .. }
        ));
        assert!(matches!(
            parse_expr_str("f 42").unwrap().kind,
            ExprKind::PrefixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("f 0t+").unwrap().kind,
            ExprKind::PrefixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("f true").unwrap().kind,
            ExprKind::PrefixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("f 1.5").unwrap().kind,
            ExprKind::PrefixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("f \"hi\"").unwrap().kind,
            ExprKind::PrefixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("f null").unwrap().kind,
            ExprKind::PrefixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("a b 5").unwrap().kind,
            ExprKind::InfixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("a dot [1, 2]").unwrap().kind,
            ExprKind::InfixCall { .. }
        ));
        assert!(matches!(
            parse_expr_str("[1, 2] dot [3, 4]").unwrap().kind,
            ExprKind::InfixCall { .. }
        ));
    }

    #[test]
    fn parses_vectors_repeats_and_indexed_assign_targets() {
        let src = "
            struct Box { var arr: vec<vec<i3, 2>, 3> }
            func main() -> i27 {
                var a: vec<i27, 4> = [1, 2, 3, 4]
                val b: vec<i27, 4> = [0; 4]
                val e: vec<i27, 0> = []
                var bx: Box = Box { arr: [[1, 2]; 3] }
                a[1] = 10
                bx.arr[0][1] += 2
                return a[1]
            }
        ";
        let prog = parse(tokenize(src).unwrap()).unwrap();
        assert_eq!(prog.items.len(), 2);
    }

    #[test]
    fn enforces_precedence_and_rejects_chains_and_unparen_mixing() {
        assert!(parse_expr_str("a < b < c").is_err());
        assert!(parse_expr_str("println x + 1").is_err());
        assert!(parse_expr_str("f 42 + 1").is_err());
        assert!(parse_expr_str("f 42 43").is_err());
        assert!(parse_expr_str("a dot b + 1").is_err());
        assert!(parse_expr_str("(a dot b) + 1").is_ok());
        assert!(parse(tokenize("func main() -> i27 { return (a = 1) }").unwrap()).is_err());
    }

    #[test]
    fn parses_structs_enums_methods_headers_and_patterns() {
        let src = "
            struct Color { val hue: i9, val sat: i9 }
            struct Rect {
                var x: i9
                var y: i9
                var color: Color
                func move_x(var self, dx: i9) -> unit {
                    self.x += dx
                }
                func area(self) -> i27 { return 0 }
            }
            func i9.bump(var self, d: i9) -> unit {
                self += d
            }
            enum Shape {
                Point,
                Circle(val r: i27),
            }
            func main() -> i27 {
                var r: Rect = Rect { x: 1, y: 2, color: Color { hue: 0, sat: 1 } }
                r.color.hue = 3
                if (Color { hue: 0, sat: 1 }).hue == 0 {
                    r.move_x(1)
                }
                val s: Shape = Shape.Circle(5)
                val out: i27 = match s {
                    Shape.Point -> 0
                    Shape.Circle(rad) -> rad
                }
                return out
            }
        ";
        let prog = parse(tokenize(src).unwrap()).unwrap();
        assert_eq!(prog.items.len(), 5);
        // `var func` syntax must be rejected
        assert!(parse(
            tokenize("struct BadM { var x: i9, var func bump() -> unit { self.x += 1 } }").unwrap()
        )
        .is_err());
        // Same-line struct without comma must fail
        assert!(parse(tokenize("struct Bad { val a: i9 val b: i9 }").unwrap()).is_err());
        // Control header struct literal without parens stops at '{' and fails expecting '}' / body
        assert!(parse(
            tokenize("func main() -> i27 { if Color { hue: 0 } == 0 { return 1 }; return 0 }")
                .unwrap()
        )
        .is_err());
    }
}
