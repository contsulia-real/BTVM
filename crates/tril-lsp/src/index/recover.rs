//! Fault-tolerant token-level recovery for incomplete Tril buffers mid-typing.

use tril::lexer::{Kw, Token, TokenKind};
use tril::span::Span;

use super::docs::extract_leading_doc_comment;
use super::walk::{
    DeclSymbol, ImportEntry, ImportTarget, LocalSymbol, ParsedModuleInfo, SymbolKindTag,
};

pub fn recover_from_tokens(source: &str, tokens: &[Token]) -> ParsedModuleInfo {
    let mut decls = Vec::new();
    let mut locals = Vec::new();
    let mut imports = Vec::new();
    let full_scope = Span::new(0, source.len(), 1, 1);

    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut cur_fn_scope = full_scope;

    while i < tokens.len() {
        match &tokens[i].kind {
            TokenKind::LBrace => {
                brace_depth += 1;
                i += 1;
            }
            TokenKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
                if brace_depth == 0 {
                    cur_fn_scope = full_scope;
                }
                i += 1;
            }
            TokenKind::LParen => {
                paren_depth += 1;
                i += 1;
            }
            TokenKind::RParen => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            TokenKind::Kw(Kw::Use) if brace_depth == 0 => {
                let start_span = tokens[i].span;
                i += 1;
                let mut path = Vec::new();
                while i < tokens.len() {
                    if let TokenKind::Ident(seg) = &tokens[i].kind {
                        path.push(seg.clone());
                        i += 1;
                        if matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Dot)) {
                            i += 1;
                            continue;
                        }
                    }
                    break;
                }
                if !path.is_empty() {
                    match tokens.get(i).map(|t| &t.kind) {
                        Some(TokenKind::Kw(Kw::As)) => {
                            if let Some(Token {
                                kind: TokenKind::Ident(alias),
                                span,
                                ..
                            }) = tokens.get(i + 1)
                            {
                                imports.push(ImportEntry {
                                    local_name: alias.clone(),
                                    target: ImportTarget::Module { path },
                                    span: start_span.merge(*span),
                                });
                                i += 2;
                            }
                        }
                        Some(TokenKind::LBrace) => {
                            i += 1;
                            while i < tokens.len()
                                && !matches!(tokens[i].kind, TokenKind::RBrace | TokenKind::Eof)
                            {
                                if let TokenKind::Ident(item) = &tokens[i].kind {
                                    let mut local_name = item.clone();
                                    let mut end_sp = tokens[i].span;
                                    i += 1;
                                    if matches!(
                                        tokens.get(i).map(|t| &t.kind),
                                        Some(TokenKind::Kw(Kw::As))
                                    ) && let Some(Token {
                                        kind: TokenKind::Ident(alias),
                                        span,
                                        ..
                                    }) = tokens.get(i + 1)
                                    {
                                        local_name = alias.clone();
                                        end_sp = *span;
                                        i += 2;
                                    }
                                    imports.push(ImportEntry {
                                        local_name,
                                        target: ImportTarget::Symbol {
                                            path: path.clone(),
                                            item: item.clone(),
                                        },
                                        span: start_span.merge(end_sp),
                                    });
                                } else {
                                    i += 1;
                                }
                            }
                        }
                        Some(TokenKind::Star) => {
                            let end_sp = tokens[i].span;
                            imports.push(ImportEntry {
                                local_name: "*".into(),
                                target: ImportTarget::Glob { path },
                                span: start_span.merge(end_sp),
                            });
                            i += 1;
                        }
                        _ => {
                            if let Some(last) = path.last() {
                                let end_sp = tokens
                                    .get(i.saturating_sub(1))
                                    .map_or(start_span, |t| t.span);
                                imports.push(ImportEntry {
                                    local_name: last.clone(),
                                    target: ImportTarget::Module { path },
                                    span: start_span.merge(end_sp),
                                });
                            }
                        }
                    }
                }
            }
            TokenKind::Kw(Kw::Func) if brace_depth == 0 => {
                let start_sp = tokens[i].span;
                let is_pub = i > 0 && matches!(tokens[i - 1].kind, TokenKind::Kw(Kw::Pub));
                i += 1;
                if let Some(Token {
                    kind: TokenKind::Ident(name),
                    span: name_span,
                }) = tokens.get(i).cloned()
                {
                    cur_fn_scope =
                        Span::new(start_sp.start, source.len(), start_sp.line, start_sp.col);
                    decls.push(DeclSymbol {
                        name: name.clone(),
                        container: None,
                        kind: SymbolKindTag::Function,
                        is_pub,
                        detail: format!("func {name}(...)"),
                        doc: extract_leading_doc_comment(source, start_sp),
                        full_span: start_sp.merge(name_span),
                        name_span,
                        children: Vec::new(),
                        params: Vec::new(),
                    });
                    i += 1;
                }
            }
            TokenKind::Kw(Kw::Val) | TokenKind::Kw(Kw::Var)
                if brace_depth > 0 && paren_depth == 0 =>
            {
                let is_var = matches!(tokens[i].kind, TokenKind::Kw(Kw::Var));
                i += 1;
                if let Some(Token {
                    kind: TokenKind::Ident(name),
                    span: name_span,
                }) = tokens.get(i).cloned()
                {
                    let mut ty = None;
                    if matches!(tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::Colon))
                        && let Some(ty_str) = recover_type_tokens(tokens, i + 2)
                    {
                        ty = Some(ty_str);
                    }
                    locals.push(LocalSymbol {
                        name,
                        ty,
                        is_var,
                        is_param: false,
                        name_span,
                        scope_span: cur_fn_scope,
                    });
                    i += 1;
                }
            }
            TokenKind::Ident(name) if brace_depth > 0 && paren_depth > 0 => {
                if matches!(tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::Colon)) {
                    let is_var = i > 0 && matches!(tokens[i - 1].kind, TokenKind::Kw(Kw::Var));
                    let ty = recover_type_tokens(tokens, i + 2);
                    locals.push(LocalSymbol {
                        name: name.clone(),
                        ty,
                        is_var,
                        is_param: true,
                        name_span: tokens[i].span,
                        scope_span: cur_fn_scope,
                    });
                }
                i += 1;
            }
            _ => i += 1,
        }
    }

    ParsedModuleInfo {
        decls,
        extend_methods: Vec::new(),
        locals,
        imports,
    }
}

fn recover_type_tokens(tokens: &[Token], mut idx: usize) -> Option<String> {
    let mut out = String::new();
    let mut angle = 0usize;
    if matches!(
        tokens.get(idx).map(|t| &t.kind),
        Some(TokenKind::Kw(Kw::Var))
    ) {
        out.push_str("var ");
        idx += 1;
    }
    while let Some(tok) = tokens.get(idx) {
        match &tok.kind {
            TokenKind::Ident(s) => out.push_str(s),
            TokenKind::Dot => out.push('.'),
            TokenKind::Lt => {
                angle += 1;
                out.push('<');
            }
            TokenKind::Gt => {
                if angle == 0 {
                    break;
                }
                angle -= 1;
                out.push('>');
            }
            TokenKind::Comma if angle > 0 => out.push_str(", "),
            TokenKind::IntLit(n) if angle > 0 => out.push_str(n),
            TokenKind::Question => {
                out.push('?');
                break;
            }
            _ => break,
        }
        idx += 1;
    }
    (!out.is_empty()).then_some(out)
}
