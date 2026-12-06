//! Submodule extracted from parent module.

use super::*;

mod items;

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
                TokenKind::Ident(ref kw)
                    if kw == "type" && matches!(self.peek_at(1).kind, TokenKind::Ident(_)) =>
                {
                    items.push(TopItem::TypeAlias(self.parse_type_alias(is_pub, pub_span)?));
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

    pub(super) fn parse_type_alias(
        &mut self,
        is_pub: bool,
        pub_span: Option<Span>,
    ) -> Result<TypeAliasDecl, CompileError> {
        let kw_tok = self.advance();
        let start = pub_span.map_or(kw_tok.span, |s| s.merge(kw_tok.span));
        let (name, _) = self.expect_ident("expected type alias name after `type`")?;
        let generics = if self.peek().kind == TokenKind::Lt {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        self.expect(TokenKind::Eq, "expected '=' in type alias declaration")?;
        let target = self.parse_type()?;
        let span = start.merge(target.span);
        Ok(TypeAliasDecl {
            is_pub,
            name,
            generics,
            target,
            span,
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
        if self.peek().kind == TokenKind::LParen {
            if is_var {
                return Err(CompileError::new(
                    start_span_opt.unwrap_or(self.peek().span),
                    "`var` view qualifier is not allowed on tuple types",
                ));
            }
            let open = self.advance();
            if self.peek().kind == TokenKind::RParen {
                let close = self.advance();
                return Ok(TypeRef::simple("unit", open.span.merge(close.span)));
            }
            let first = self.parse_type()?;
            if self.peek().kind == TokenKind::RParen {
                let close = self.advance();
                let mut grouped = first;
                grouped.span = open.span.merge(close.span);
                return Ok(grouped);
            }
            self.expect(TokenKind::Comma, "expected ',' or ')' in tuple type")?;
            let mut elems = vec![first];
            while self.peek().kind != TokenKind::RParen {
                elems.push(self.parse_type()?);
                if self.peek().kind == TokenKind::Comma {
                    self.advance();
                    continue;
                }
                break;
            }
            let close = self.expect(TokenKind::RParen, "expected ')' closing tuple type")?;
            return Ok(TypeRef {
                is_var: false,
                path: Vec::new(),
                generics: Vec::new(),
                nullable: false,
                span: open.span.merge(close.span),
                tuple_elems: Some(elems),
                func_sig: None,
            });
        }
        if self.peek().kind == TokenKind::Kw(Kw::Func) {
            let ftok = self.advance();
            let start = start_span_opt.map_or(ftok.span, |s| s.merge(ftok.span));
            self.expect(
                TokenKind::LParen,
                "expected '(' after `func` in function type",
            )?;
            let mut params = Vec::new();
            while self.peek().kind != TokenKind::RParen {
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
                // Optional parameter name `name: Type` inside function type.
                if matches!(self.peek().kind, TokenKind::Ident(_))
                    && self.peek_at(1).kind == TokenKind::Colon
                {
                    self.advance();
                    self.advance();
                }
                let pty = self.parse_type()?;
                params.push((mode, pty));
                if self.peek().kind == TokenKind::Comma {
                    self.advance();
                    continue;
                }
                break;
            }
            let close = self.expect(
                TokenKind::RParen,
                "expected ')' closing function type parameters",
            )?;
            let ret = if self.peek().kind == TokenKind::Arrow {
                self.advance();
                self.parse_type()?
            } else {
                TypeRef::simple("unit", close.span)
            };
            let span = start.merge(ret.span);
            return Ok(TypeRef {
                is_var,
                path: Vec::new(),
                generics: Vec::new(),
                nullable: false,
                span,
                tuple_elems: None,
                func_sig: Some(Box::new(FuncTypeRef { params, ret })),
            });
        }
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
            tuple_elems: None,
            func_sig: None,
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
                            TypeArg::Type(TypeRef::simple(name.clone(), span))
                        })
                        .collect();
                    method.receiver = Some(TypeRef::named(vec![name.clone()], args, start));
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
}
