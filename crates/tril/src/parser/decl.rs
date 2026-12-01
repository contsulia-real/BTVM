//! Submodule extracted from parent module.

use super::*;

impl Parser {
    pub(super) fn parse_program(&mut self) -> Result<Program, CompileError> {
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

    pub(super) fn parse_use(&mut self, pub_span: Option<Span>) -> Result<UseDecl, CompileError> {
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

    pub(super) fn parse_type(&mut self) -> Result<TypeRef, CompileError> {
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

    pub(super) fn parse_type_arg(&mut self) -> Result<TypeArg, CompileError> {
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

    pub(super) fn parse_field_decl(
        &mut self,
        pub_span: Option<Span>,
    ) -> Result<FieldDecl, CompileError> {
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

    pub(super) fn parse_generic_params(&mut self) -> Result<Vec<GenericParam>, CompileError> {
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

    pub(super) fn parse_implements_list(&mut self) -> Result<Vec<TypeRef>, CompileError> {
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

    pub(super) fn parse_struct(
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

    pub(super) fn parse_enum(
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

    pub(super) fn parse_func(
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

    pub(super) fn parse_signature_tail(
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

    pub(super) fn parse_interface(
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

    pub(super) fn parse_extend(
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

    pub(super) fn parse_binding(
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
}
