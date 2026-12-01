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
            let pub_span = if self.peek().kind == TokenKind::Kw(Kw::Pub) {
                Some(self.advance().span)
            } else {
                None
            };
            let is_pub = pub_span.is_some();
            match self.peek().kind {
                TokenKind::Kw(Kw::Use) => {
                    items.push(TopItem::Use(self.parse_use(pub_span)?));
                    self.consume_stmt_sep()?;
                }
                TokenKind::Kw(Kw::Struct) => {
                    items.push(TopItem::Struct(self.parse_struct(is_pub, pub_span)?))
                }
                TokenKind::Kw(Kw::Enum) => {
                    let (decl, methods) = self.parse_enum(is_pub, pub_span)?;
                    items.push(TopItem::Enum(decl));
                    items.extend(methods.into_iter().map(TopItem::Func));
                }
                TokenKind::Kw(Kw::Interface) => {
                    items.push(TopItem::Interface(self.parse_interface(is_pub, pub_span)?))
                }
                TokenKind::Kw(Kw::Extend) => {
                    items.push(TopItem::Extend(self.parse_extend(is_pub, pub_span)?))
                }
                TokenKind::Kw(Kw::Func) => {
                    items.push(TopItem::Func(self.parse_func(true, is_pub, pub_span)?))
                }
                TokenKind::Kw(Kw::Val | Kw::Var) => {
                    items.push(TopItem::Binding(self.parse_binding(is_pub, pub_span)?));
                    self.consume_stmt_sep()?;
                }
                TokenKind::Ident(_)
                    if matches!(self.peek_at(1).kind, TokenKind::Colon | TokenKind::Eq) =>
                {
                    items.push(TopItem::Binding(self.parse_binding(is_pub, pub_span)?));
                    self.consume_stmt_sep()?;
                }
                _ => {
                    return Err(CompileError::new(
                        self.peek().span,
                        "expected top-level `use`, `struct`, `enum`, `interface`, `extend`, `func`, `val`, or `var` declaration",
                    ));
                }
            }
        }
        Ok(Program { items })
    }

    fn parse_use(&mut self, pub_span: Option<Span>) -> Result<UseDecl, CompileError> {
        let use_tok = self.expect(TokenKind::Kw(Kw::Use), "expected 'use'")?;
        let start_span = pub_span.map_or(use_tok.span, |s| s.merge(use_tok.span));
        let (first, first_span) = self.expect_ident("expected module path after `use`")?;
        let mut path = vec![first];
        let mut end_span = first_span;
        let is_pub = pub_span.is_some();

        while self.peek().kind == TokenKind::Dot {
            self.advance();
            match self.peek().kind {
                TokenKind::Star => {
                    let star = self.advance();
                    return Ok(UseDecl {
                        is_pub,
                        path,
                        kind: UseKind::Glob,
                        span: start_span.merge(star.span),
                    });
                }
                TokenKind::LBrace => {
                    let open = self.advance();
                    self.skip_newlines();
                    let mut group = Vec::new();
                    loop {
                        match self.peek().kind {
                            TokenKind::RBrace => {
                                let close = self.advance();
                                if group.is_empty() {
                                    return Err(CompileError::new(
                                        open.span.merge(close.span),
                                        "empty `use` import group",
                                    ));
                                }
                                return Ok(UseDecl {
                                    is_pub,
                                    path,
                                    kind: UseKind::Group(group),
                                    span: start_span.merge(close.span),
                                });
                            }
                            TokenKind::Eof => {
                                return Err(CompileError::new(open.span, "unclosed `use` group"));
                            }
                            _ => {
                                let (name, nspan) =
                                    self.expect_ident("expected symbol name in `use` group")?;
                                let mut item_end = nspan;
                                let alias = if self.peek().kind == TokenKind::Kw(Kw::As) {
                                    self.advance();
                                    let (aname, aspan) =
                                        self.expect_ident("expected alias after `as`")?;
                                    item_end = aspan;
                                    Some(aname)
                                } else {
                                    None
                                };
                                group.push(UseGroupItem {
                                    name,
                                    alias,
                                    span: nspan.merge(item_end),
                                });
                            }
                        }
                        self.consume_braced_sep(
                            "`use` group entries on the same line must be separated by ','",
                        )?;
                    }
                }
                _ => {
                    let (seg, sspan) =
                        self.expect_ident("expected identifier, '{', or '*' after '.' in `use`")?;
                    path.push(seg);
                    end_span = sspan;
                }
            }
        }

        let alias = if self.peek().kind == TokenKind::Kw(Kw::As) {
            self.advance();
            let (aname, aspan) = self.expect_ident("expected alias after `as`")?;
            end_span = aspan;
            Some(aname)
        } else {
            None
        };
        Ok(UseDecl {
            is_pub,
            path,
            kind: UseKind::Path { alias },
            span: start_span.merge(end_span),
        })
    }

    fn parse_type(&mut self) -> Result<TypeRef, CompileError> {
        let mut start_span_opt: Option<Span> = None;
        let is_var = if self.peek().kind == TokenKind::Kw(Kw::Var) {
            let vtok = self.advance();
            start_span_opt = Some(vtok.span);
            true
        } else {
            false
        };
        let (first, first_span) = self.expect_ident("expected type name")?;
        let start_span = start_span_opt.map_or(first_span, |s| s.merge(first_span));
        let mut path = vec![first];
        let mut end_span = first_span;
        while self.peek().kind == TokenKind::Dot {
            if is_var && path[0] == "ptr" {
                return Err(CompileError::new(
                    self.peek().span,
                    "`var ptr<T>` cannot have module path qualifiers after `ptr`",
                ));
            }
            self.advance();
            let (seg, sspan) = self.expect_ident("expected type name segment after '.'")?;
            path.push(seg);
            end_span = sspan;
        }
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
            is_var,
            path,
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

    fn parse_field_decl(&mut self, pub_span: Option<Span>) -> Result<FieldDecl, CompileError> {
        let mut kw_span = None;
        let mutability = match self.peek().kind {
            TokenKind::Kw(Kw::Val) => {
                kw_span = Some(self.advance().span);
                Mutability::Val
            }
            TokenKind::Kw(Kw::Var) => {
                kw_span = Some(self.advance().span);
                Mutability::Var
            }
            _ => Mutability::Val,
        };
        let (name, name_span) = self.expect_ident("expected field name")?;
        self.expect(TokenKind::Colon, "expected ':' before field type")?;
        let ty = self.parse_type()?;
        let start = pub_span.or(kw_span).unwrap_or(name_span);
        let span = start.merge(ty.span);
        Ok(FieldDecl {
            is_pub: pub_span.is_some(),
            mutability,
            name,
            ty,
            span,
        })
    }

    fn parse_generic_params(&mut self) -> Result<Vec<GenericParam>, CompileError> {
        let lt = self.expect(TokenKind::Lt, "expected '<'")?;
        let mut params = Vec::new();
        loop {
            match self.peek().kind {
                TokenKind::Gt => {
                    let close = self.advance();
                    if params.is_empty() {
                        return Err(CompileError::new(
                            lt.span.merge(close.span),
                            "empty generic parameter list `<>` is not allowed",
                        ));
                    }
                    return Ok(params);
                }
                TokenKind::Kw(Kw::Const) => {
                    let ctok = self.advance();
                    let (name, nspan) =
                        self.expect_ident("expected const generic parameter name")?;
                    let (ty, end_span) = if self.peek().kind == TokenKind::Colon {
                        self.advance();
                        let t = self.parse_type()?;
                        let ts = t.span;
                        (Some(t), ts)
                    } else {
                        (None, nspan)
                    };
                    params.push(GenericParam::Const {
                        name,
                        ty,
                        span: ctok.span.merge(end_span),
                    });
                }
                _ => {
                    let (name, mut span) = self.expect_ident("expected generic parameter name")?;
                    let mut bounds = Vec::new();
                    if self.peek().kind == TokenKind::Colon {
                        self.advance();
                        loop {
                            let bound = self.parse_type()?;
                            span = span.merge(bound.span);
                            bounds.push(bound);
                            if self.peek().kind == TokenKind::Plus {
                                self.advance();
                                continue;
                            }
                            break;
                        }
                    }
                    params.push(GenericParam::Type { name, bounds, span });
                }
            }
            if self.peek().kind == TokenKind::Comma {
                self.advance();
            } else if self.peek().kind != TokenKind::Gt {
                return Err(CompileError::new(
                    self.peek().span,
                    "expected ',' or '>' in generic parameter list",
                ));
            }
        }
    }

    fn parse_implements_list(&mut self) -> Result<Vec<TypeRef>, CompileError> {
        let mut implements = Vec::new();
        if self.peek().kind == TokenKind::Colon {
            self.advance();
            loop {
                implements.push(self.parse_type()?);
                if self.peek().kind == TokenKind::Plus {
                    self.advance();
                    continue;
                }
                break;
            }
        }
        Ok(implements)
    }

    fn parse_struct(
        &mut self,
        is_pub: bool,
        pub_span: Option<Span>,
    ) -> Result<StructDecl, CompileError> {
        let st_tok = self.expect(TokenKind::Kw(Kw::Struct), "expected 'struct'")?;
        let start = pub_span.map_or(st_tok.span, |s| s.merge(st_tok.span));
        let (name, _) = self.expect_ident("expected struct name")?;
        let generics = if self.peek().kind == TokenKind::Lt {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        let implements = self.parse_implements_list()?;
        self.skip_newlines();
        let open = self.expect(TokenKind::LBrace, "expected '{' after struct name")?;
        let mut fields = Vec::new();
        let mut methods = Vec::new();
        self.skip_newlines();
        loop {
            if self.peek().kind == TokenKind::RBrace {
                let close = self.advance();
                return Ok(StructDecl {
                    is_pub,
                    name,
                    generics,
                    implements,
                    fields,
                    methods,
                    span: start.merge(close.span),
                });
            }
            if self.peek().kind == TokenKind::Eof {
                return Err(CompileError::new(
                    open.span,
                    "unclosed 'struct' declaration",
                ));
            }
            let m_pub_span = if self.peek().kind == TokenKind::Kw(Kw::Pub) {
                Some(self.advance().span)
            } else {
                None
            };
            match self.peek().kind {
                TokenKind::Kw(Kw::Func) => {
                    methods.push(self.parse_func(false, m_pub_span.is_some(), m_pub_span)?);
                }
                TokenKind::Kw(Kw::Val | Kw::Var) | TokenKind::Ident(_) => {
                    fields.push(self.parse_field_decl(m_pub_span)?);
                }
                _ => {
                    return Err(CompileError::new(
                        self.peek().span,
                        "expected field (`val`/`var` or `name: Type`) or method (`func`) in struct",
                    ));
                }
            }
            self.consume_braced_sep("struct entries on the same line must be separated by ','")?;
        }
    }

    fn parse_enum(
        &mut self,
        is_pub: bool,
        pub_span: Option<Span>,
    ) -> Result<(EnumDecl, Vec<FuncDecl>), CompileError> {
        let en_tok = self.expect(TokenKind::Kw(Kw::Enum), "expected 'enum'")?;
        let start = pub_span.map_or(en_tok.span, |s| s.merge(en_tok.span));
        let (name, _) = self.expect_ident("expected enum name")?;
        let generics = if self.peek().kind == TokenKind::Lt {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        let implements = self.parse_implements_list()?;
        self.skip_newlines();
        let open = self.expect(TokenKind::LBrace, "expected '{' after enum name")?;
        let mut variants = Vec::new();
        let mut methods = Vec::new();
        self.skip_newlines();
        loop {
            match self.peek().kind {
                TokenKind::RBrace => {
                    let close = self.advance();
                    return Ok((
                        EnumDecl {
                            is_pub,
                            name,
                            generics,
                            implements,
                            variants,
                            span: start.merge(close.span),
                        },
                        methods,
                    ));
                }
                TokenKind::Kw(Kw::Func | Kw::Pub) => {
                    let vis =
                        (self.peek().kind == TokenKind::Kw(Kw::Pub)).then(|| self.advance().span);
                    let mut method = self.parse_func(false, vis.is_some(), vis)?;
                    // Enum methods share the existing receiver-method registration and dispatch path.
                    let args = generics
                        .iter()
                        .map(|p| {
                            let (name, span) = match p {
                                GenericParam::Type { name, span, .. }
                                | GenericParam::Const { name, span, .. } => (name, *span),
                            };
                            TypeArg::Type(TypeRef {
                                is_var: false,
                                path: vec![name.clone()],
                                generics: Vec::new(),
                                nullable: false,
                                span,
                            })
                        })
                        .collect();
                    method.receiver = Some(TypeRef {
                        is_var: false,
                        path: vec![name.clone()],
                        generics: args,
                        nullable: false,
                        span: start,
                    });
                    method.generics.splice(..0, generics.iter().cloned());
                    methods.push(method);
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
                            vfields.push(self.parse_field_decl(None)?);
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

    fn parse_func(
        &mut self,
        allow_receiver: bool,
        is_pub: bool,
        pub_span: Option<Span>,
    ) -> Result<FuncDecl, CompileError> {
        let fn_tok = self.expect(TokenKind::Kw(Kw::Func), "expected 'func'")?;
        let start_span = pub_span.map_or(fn_tok.span, |s| s.merge(fn_tok.span));
        let leading_generics = if allow_receiver && self.peek().kind == TokenKind::Lt {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        let (first_name, first_span) = self.expect_ident("expected function name")?;
        let mut segs = vec![first_name];
        let mut seg_end = first_span;
        while self.peek().kind == TokenKind::Dot {
            if !allow_receiver {
                return Err(CompileError::new(
                    self.peek().span,
                    "embedded struct methods cannot specify an explicit receiver type",
                ));
            }
            self.advance();
            let (next_seg, nspan) =
                self.expect_ident("expected extension method or path segment after '.'")?;
            segs.push(next_seg);
            seg_end = nspan;
        }
        let (receiver, name, generics) = if allow_receiver
            && self.looks_like_generic_followed_by_dot()
        {
            let recv_generics = self.try_parse_generic_args(false);
            if recv_generics.is_empty() {
                return Err(CompileError::new(
                    self.peek().span,
                    "invalid generic arguments on receiver type",
                ));
            }
            let recv_end = self.tokens[self.pos - 1].span;
            self.expect(TokenKind::Dot, "expected '.' after receiver type arguments")?;
            let (mname, _) = self.expect_ident("expected extension method name")?;
            let trailing = if self.peek().kind == TokenKind::Lt {
                self.parse_generic_params()?
            } else {
                Vec::new()
            };
            let mut combined = leading_generics;
            combined.extend(trailing);
            let recv_ty = TypeRef {
                is_var: false,
                path: segs,
                generics: recv_generics,
                nullable: false,
                span: first_span.merge(recv_end),
            };
            (Some(recv_ty), mname, combined)
        } else if segs.len() >= 2 {
            let mname = segs.pop().unwrap();
            let trailing = if self.peek().kind == TokenKind::Lt {
                self.parse_generic_params()?
            } else {
                Vec::new()
            };
            let mut combined = leading_generics;
            combined.extend(trailing);
            let recv_ty = TypeRef {
                is_var: false,
                path: segs,
                generics: Vec::new(),
                nullable: false,
                span: first_span.merge(seg_end),
            };
            (Some(recv_ty), mname, combined)
        } else {
            if let Some(first_gp) = leading_generics.first() {
                let gspan = match first_gp {
                    GenericParam::Type { span, .. } | GenericParam::Const { span, .. } => *span,
                };
                return Err(CompileError::new(
                        gspan,
                        "generic parameters on free functions must follow the function name (e.g. `func f<T>(...)`)",
                    ));
            }
            let trailing = if self.peek().kind == TokenKind::Lt {
                self.parse_generic_params()?
            } else {
                Vec::new()
            };
            (None, segs.pop().unwrap(), trailing)
        };
        let (self_param, params, return_type) = self.parse_signature_tail()?;
        self.skip_newlines();
        let body = self.parse_block()?;
        let span = start_span.merge(body.span);
        Ok(FuncDecl {
            is_pub,
            generics,
            self_param,
            name,
            receiver,
            params,
            return_type,
            body,
            span,
        })
    }

    fn parse_signature_tail(
        &mut self,
    ) -> Result<(Option<SelfParam>, Vec<Param>, TypeRef), CompileError> {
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
            TokenKind::Kw(Kw::Move) if matches!(&self.peek_at(1).kind, TokenKind::Ident(s) if s == "self") =>
            {
                self.advance();
                let stok = self.advance();
                if self.peek().kind == TokenKind::Colon {
                    return Err(CompileError::new(
                        stok.span,
                        "method receiver `move self` must omit explicit `: Type`",
                    ));
                }
                self_param = Some(SelfParam::Move);
            }
            TokenKind::Kw(Kw::Val) if matches!(&self.peek_at(1).kind, TokenKind::Ident(s) if s == "self") =>
            {
                self.advance();
                let stok = self.advance();
                if self.peek().kind == TokenKind::Colon {
                    return Err(CompileError::new(
                        stok.span,
                        "method receiver `val self` must omit explicit `: Type`",
                    ));
                }
                self_param = Some(SelfParam::Val);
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
            let mode = match self.peek().kind {
                TokenKind::Kw(Kw::Var) => {
                    self.advance();
                    ParamMode::Var
                }
                TokenKind::Kw(Kw::Move) => {
                    self.advance();
                    ParamMode::Move
                }
                TokenKind::Kw(Kw::Val) => {
                    self.advance();
                    ParamMode::Val
                }
                _ => ParamMode::Val,
            };
            let is_variadic = self.peek().kind == TokenKind::Ellipsis;
            if is_variadic {
                if mode != ParamMode::Val {
                    return Err(CompileError::new(
                        p_start,
                        "variadic parameters cannot use var or move",
                    ));
                }
                self.advance();
            }
            let (pname, _) = self.expect_ident("expected parameter name")?;
            self.expect(TokenKind::Colon, "expected ':' before parameter type")?;
            let pty = self.parse_type()?;
            let span = p_start.merge(pty.span);
            params.push(Param {
                is_variadic,
                mode,
                name: pname,
                ty: pty,
                span,
            });
            if self.peek().kind == TokenKind::Comma {
                self.advance();
                if is_variadic && self.peek().kind != TokenKind::RParen {
                    return Err(CompileError::new(
                        self.peek().span,
                        "variadic parameter must be last",
                    ));
                }
            } else {
                break;
            }
        }
        self.expect(TokenKind::RParen, "expected ')' after parameters")?;
        self.expect(TokenKind::Arrow, "expected '->' before return type")?;
        let return_type = self.parse_type()?;
        Ok((self_param, params, return_type))
    }

    fn parse_interface(
        &mut self,
        is_pub: bool,
        pub_span: Option<Span>,
    ) -> Result<InterfaceDecl, CompileError> {
        let iface_tok = self.expect(TokenKind::Kw(Kw::Interface), "expected 'interface'")?;
        let start = pub_span.map_or(iface_tok.span, |s| s.merge(iface_tok.span));
        let (name, _) = self.expect_ident("expected interface name")?;
        let generics = if self.peek().kind == TokenKind::Lt {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        self.skip_newlines();
        let open = self.expect(TokenKind::LBrace, "expected '{' after interface name")?;
        let mut methods = Vec::new();
        self.skip_newlines();
        loop {
            if self.peek().kind == TokenKind::RBrace {
                let close = self.advance();
                return Ok(InterfaceDecl {
                    is_pub,
                    name,
                    generics,
                    methods,
                    span: start.merge(close.span),
                });
            }
            if self.peek().kind == TokenKind::Eof {
                return Err(CompileError::new(
                    open.span,
                    "unclosed 'interface' declaration",
                ));
            }
            let fn_tok = self.expect(
                TokenKind::Kw(Kw::Func),
                "expected method signature (`func`) in interface",
            )?;
            let (mname, _) = self.expect_ident("expected interface method name")?;
            let mgenerics = if self.peek().kind == TokenKind::Lt {
                self.parse_generic_params()?
            } else {
                Vec::new()
            };
            let (self_param, params, return_type) = self.parse_signature_tail()?;
            let mspan = fn_tok.span.merge(return_type.span);
            methods.push(InterfaceMethodSig {
                name: mname,
                generics: mgenerics,
                self_param,
                params,
                return_type,
                span: mspan,
            });
            self.consume_braced_sep("interface methods on the same line must be separated by ','")?;
        }
    }

    fn parse_extend(
        &mut self,
        is_pub: bool,
        pub_span: Option<Span>,
    ) -> Result<ExtendDecl, CompileError> {
        let ext_tok = self.expect(TokenKind::Kw(Kw::Extend), "expected 'extend'")?;
        let start = pub_span.map_or(ext_tok.span, |s| s.merge(ext_tok.span));
        let generics = if self.peek().kind == TokenKind::Lt {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        let target = self.parse_type()?;
        self.expect(
            TokenKind::Colon,
            "expected ':' before interface in `extend`",
        )?;
        let iface = self.parse_type()?;
        self.skip_newlines();
        let open = self.expect(TokenKind::LBrace, "expected '{' after `extend` header")?;
        let mut methods = Vec::new();
        self.skip_newlines();
        loop {
            if self.peek().kind == TokenKind::RBrace {
                let close = self.advance();
                return Ok(ExtendDecl {
                    is_pub,
                    generics,
                    target,
                    iface,
                    methods,
                    span: start.merge(close.span),
                });
            }
            if self.peek().kind == TokenKind::Eof {
                return Err(CompileError::new(open.span, "unclosed 'extend' block"));
            }
            methods.push(self.parse_func(false, is_pub, None)?);
            self.skip_newlines();
        }
    }

    fn parse_binding(
        &mut self,
        is_pub: bool,
        pub_span: Option<Span>,
    ) -> Result<BindingStmt, CompileError> {
        let mut kw_span = None;
        let mutability = match self.peek().kind {
            TokenKind::Kw(Kw::Val) => {
                kw_span = Some(self.advance().span);
                Mutability::Val
            }
            TokenKind::Kw(Kw::Var) => {
                kw_span = Some(self.advance().span);
                Mutability::Var
            }
            _ => Mutability::Val,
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
        let start = pub_span.or(kw_span).unwrap_or(name_span);
        Ok(BindingStmt {
            is_pub,
            mutability,
            name,
            ty,
            init,
            span: start.merge(end_span),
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

    fn parse_stmt(&mut self) -> Result<Stmt, CompileError> {
        match self.peek().kind {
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
                let (var_name, _) = self.expect_ident("expected loop variable")?;
                self.expect(TokenKind::Kw(Kw::In), "expected 'in'")?;
                let iter = self.parse_expr(true)?;
                self.skip_newlines();
                let body = self.parse_block()?;
                let span = start.merge(body.span);
                Ok(Stmt::For {
                    is_var,
                    var_name,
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

    fn starts_atom(&self) -> bool {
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

    fn parse_atom(&mut self, in_header: bool) -> Result<Expr, CompileError> {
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

    fn parse_atom_from_ident(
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

    fn parse_struct_lit(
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

    fn parse_postfix(&mut self, mut expr: Expr, in_header: bool) -> Result<Expr, CompileError> {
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

    fn looks_like_generic_followed_by_dot(&self) -> bool {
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

    fn looks_like_generic_call_or_member(&self, allow_lbrace: bool) -> bool {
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

    fn try_parse_generic_args(&mut self, allow_lbrace: bool) -> Vec<TypeArg> {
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

    fn parse_arg_list(&mut self) -> Result<(Vec<Expr>, Span), CompileError> {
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

fn expr_to_type_path_and_generics(expr: &Expr) -> Option<(Vec<String>, Vec<TypeArg>)> {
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

fn expr_to_assign_target(expr: Expr) -> Option<AssignTarget> {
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
        | Pattern::Path { span: s, .. } => *s,
    }
}

fn stmt_span(s: &Stmt) -> Span {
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
    fn variadic_signature_and_spread_argument() {
        let signature = |params: &str| parse(tokenize(&format!("func f({params}) -> unit {{}}"))?);
        let prog = signature("x: i9, ...xs: i27").unwrap();
        let TopItem::Func(f) = &prog.items[0] else {
            panic!()
        };
        assert!(!f.params[0].is_variadic);
        assert!(f.params[1].is_variadic);
        assert_eq!(f.params[1].mode, ParamMode::Val);
        for bad in ["var ...xs: i27", "move ...xs: i27", "...xs: i27, y: bool"] {
            assert!(signature(bad).is_err(), "{bad}");
        }
        let ExprKind::Call { args, .. } = parse_expr_str("f(...arr)").unwrap().kind else {
            panic!()
        };
        assert!(matches!(args[0].kind, ExprKind::Spread(_)));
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

    #[test]
    fn parses_modules_pub_use_pointers_move_and_unsafe_asm() {
        let src = "
            use a.b
            use a.b as ab
            use a.b.Sym
            pub use a.b.{X, Y as Z}
            use a.b.*

            pub struct Node {
                pub val value: i27
                var next: ptr<Node>?
                pub func drop(var self) -> unit { }
            }

            pub func consume(move n: Node, p: var ptr<i27>?) -> var ptr<i27> {
                val moved = move n
                val q: a.b.Point = a.b.Point { x: 1, y: 2 }
                unsafe {
                    *p = 10
                    val v = *p
                    asm { ADD.27 [v], [v], [q.x], 1 }
                }
                match moved {
                    a.b.Res.Ok(v) -> return v
                    _ -> {}
                }
                return null
            }
        ";
        let prog = parse(tokenize(src).unwrap()).unwrap();
        assert_eq!(prog.items.len(), 7);
    }

    #[test]
    fn parses_generics_const_lengths_and_preserves_if_lt() {
        let src = "
            pub struct Box<T> {
                pub val value: T
                pub func map<U>(self, u: U) -> Pair<T, U> {
                    return Pair<T, U> { a: self.value, b: u }
                }
            }
            pub struct Pair<A, B> { pub val a: A, pub val b: B }
            pub enum Option<T> { Some(val v: T), None }
            pub func id<T>(move x: T) -> T { return move x }
            pub func<T, const N: i27> vec<T, N>.first(self) -> T { return self[0] }
            pub func repeat<T, const N: i27>(x: T) -> vec<T, N> { return [x; N] }
            func main() -> i27 {
                val a: i27 = 1
                val b: i27 = 2
                if a < b {
                    val bx = Box<i27> { value: 3 }
                    val mb = m.Box<i27> { value: 4 }
                    val o = Option<i27>.Some(bx.value)
                    return match o {
                        Option<i27>.Some(v) -> v + mb.value
                        Option<i27>.None -> 0
                    }
                }
                if a < b and 3 > (1) {
                    return id<i27>(5)
                }
                return 0
            }
        ";
        let prog = parse(tokenize(src).unwrap()).unwrap();
        assert_eq!(prog.items.len(), 7);
        assert!(parse(tokenize("struct Empty<> { val x: i27 }").unwrap()).is_err());
        assert!(parse(tokenize("func<T> bad(x: T) -> T { return x }").unwrap()).is_err());
    }

    #[test]
    fn parses_interfaces_extends_bounds_and_var_views() {
        let src = "
            pub interface Drawable {
                func draw(self) -> i27
                func shift(var self, dx: i27) -> unit
            }
            pub interface Mapper<T> {
                func map(self, v: T) -> T
            }
            pub struct Rect: Drawable {
                pub val id: i27
                func draw(self) -> i27 { return self.id }
                func shift(var self, dx: i27) -> unit { return }
            }
            pub extend<T: Drawable> Box<T>: Mapper<i27> {
                func map(self, v: i27) -> i27 { return v }
            }
            func render<T: Drawable + Mapper<i27>>(x: T, d: Drawable, mut_d: var Drawable) -> i27 {
                val casted = x as var Drawable
                return casted.draw()
            }
        ";
        let prog = parse(tokenize(src).unwrap()).unwrap();
        assert_eq!(prog.items.len(), 5);
    }
}
