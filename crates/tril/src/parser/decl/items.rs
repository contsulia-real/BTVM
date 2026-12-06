use super::super::*;

impl Parser {
    pub(in crate::parser) fn parse_func(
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
        let (first_name, first_span) = if allow_receiver {
            self.expect_ident("expected function name")?
        } else {
            self.expect_method_name("expected function name")?
        };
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
                self.expect_method_name("expected extension method or path segment after '.'")?;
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
            let (mname, _) = self.expect_method_name("expected extension method name")?;
            let trailing = if self.peek().kind == TokenKind::Lt {
                self.parse_generic_params()?
            } else {
                Vec::new()
            };
            let mut combined = leading_generics;
            combined.extend(trailing);
            let recv_ty = TypeRef::named(segs, recv_generics, first_span.merge(recv_end));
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
            let recv_ty = TypeRef::named(segs, Vec::new(), first_span.merge(seg_end));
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
        let (body, extern_link, span) =
            if let Some((link, ext_span)) = self.try_parse_extern_link()? {
                let end_span = start_span.merge(ext_span);
                (
                    Block {
                        stmts: Vec::new(),
                        span: ext_span,
                    },
                    Some(link),
                    end_span,
                )
            } else {
                self.skip_newlines();
                let body = self.parse_block()?;
                let span = start_span.merge(body.span);
                (body, None, span)
            };
        Ok(FuncDecl {
            is_pub,
            generics,
            self_param,
            name,
            receiver,
            params,
            return_type,
            body,
            extern_link,
            span,
        })
    }

    fn try_parse_extern_link(&mut self) -> Result<Option<(ExternLink, Span)>, CompileError> {
        if !self.allow_tlib_extern
            || !matches!(&self.peek().kind, TokenKind::Ident(s) if s == "extern")
        {
            return Ok(None);
        }
        self.advance();
        let is_dyna = matches!(&self.peek().kind, TokenKind::Ident(s) if s == "dyna");
        if is_dyna {
            self.advance();
        }
        let sym_tok = self.advance();
        let symbol = match sym_tok.kind {
            TokenKind::StringLit(s) => s,
            _ => {
                return Err(CompileError::new(
                    sym_tok.span,
                    "expected extern symbol string literal",
                ));
            }
        };
        let neg = if self.peek().kind == TokenKind::Minus {
            self.advance();
            true
        } else {
            false
        };
        let fp_tok = self.advance();
        let (raw, fp_span) = match fp_tok.kind {
            TokenKind::IntLit(raw) => (raw, fp_tok.span),
            _ => {
                return Err(CompileError::new(
                    fp_tok.span,
                    "expected signed integer ABI fingerprint after extern symbol",
                ));
            }
        };
        let digits = raw.replace('_', "");
        let parsed: i64 = if neg {
            format!("-{digits}").parse()
        } else {
            digits.parse()
        }
        .map_err(|_| CompileError::new(fp_span, "invalid integer ABI fingerprint"))?;
        Ok(Some((
            ExternLink {
                dyna_dep: is_dyna.then(|| crate::ast::DynaDepRef {
                    name: String::new(),
                    version_req: String::new(),
                    preferred_hash: btvm::pkg_meta::ContentHash::ZERO,
                }),
                symbol,
                abi_fingerprint: parsed,
            },
            fp_span,
        )))
    }

    pub(in crate::parser) fn parse_signature_tail(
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

    pub(in crate::parser) fn parse_interface(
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
        let supers = self.parse_implements_list()?;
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
                    supers,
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
            let (mname, _) = self.expect_method_name("expected interface method name")?;
            let mgenerics = if self.peek().kind == TokenKind::Lt {
                self.parse_generic_params()?
            } else {
                Vec::new()
            };
            let (self_param, params, return_type) = self.parse_signature_tail()?;
            let mut mspan = fn_tok.span.merge(return_type.span);
            let body = if self.peek().kind == TokenKind::LBrace {
                let block = self.parse_block()?;
                mspan = mspan.merge(block.span);
                Some(block)
            } else {
                None
            };
            methods.push(InterfaceMethodSig {
                name: mname,
                generics: mgenerics,
                self_param,
                params,
                return_type,
                body,
                span: mspan,
            });
            self.consume_braced_sep("interface methods on the same line must be separated by ','")?;
        }
    }

    pub(in crate::parser) fn parse_extend(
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

    pub(in crate::parser) fn parse_binding(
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
        let extern_link = if init.is_none() {
            if let Some((link, ext_span)) = self.try_parse_extern_link()? {
                end_span = ext_span;
                Some(link)
            } else {
                None
            }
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
            extern_link,
            span: start.merge(end_span),
        })
    }
}
