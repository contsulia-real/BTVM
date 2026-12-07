//! Top-level and member declaration formatting.

use std::collections::HashSet;
use std::fmt::Write;

use crate::ast::{
    BindingStmt, EnumDecl, EnumVariantDecl, ExtendDecl, FieldDecl, FuncDecl, GenericParam,
    InterfaceDecl, InterfaceMethodSig, Mutability, Param, ParamMode, Program, SelfParam,
    StructDecl, TopItem, TypeAliasDecl, TypeArg, TypeRef, UseDecl, UseKind,
};
use crate::span::Span;

use super::Fmt;

fn item_span(item: &TopItem) -> Span {
    match item {
        TopItem::Use(d) => d.span,
        TopItem::Func(d) => d.span,
        TopItem::Binding(d) => d.span,
        TopItem::Struct(d) => d.span,
        TopItem::Enum(d) => d.span,
        TopItem::Interface(d) => d.span,
        TopItem::Extend(d) => d.span,
        TopItem::TypeAlias(d) => d.span,
    }
}

fn collect_type_names(ty: &TypeRef, out: &mut HashSet<String>) {
    if let Some(elems) = &ty.tuple_elems {
        for el in elems {
            collect_type_names(el, out);
        }
        return;
    }
    if let Some(sig) = &ty.func_sig {
        for (_, pty) in &sig.params {
            collect_type_names(pty, out);
        }
        collect_type_names(&sig.ret, out);
        return;
    }
    for seg in &ty.path {
        out.insert(seg.clone());
    }
    for arg in &ty.generics {
        if let TypeArg::Type(t) = arg {
            collect_type_names(t, out);
        }
    }
}

fn generic_param_name(gp: &GenericParam) -> &str {
    match gp {
        GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => name,
    }
}

impl<'a> Fmt<'a> {
    pub(crate) fn format_program(&mut self, prog: &Program) {
        let mut i = 0usize;
        let mut emitted_any = false;
        let mut prev_was_use = false;

        while i < prog.items.len() {
            let item = &prog.items[i];
            let sp = item_span(item);
            let is_use = matches!(item, TopItem::Use(_));

            if emitted_any {
                if !is_use || !prev_was_use {
                    if !self.out.ends_with("\n\n") {
                        self.out.push('\n');
                    }
                } else if self
                    .comments
                    .has_blank_between(self.comments.last_line, sp.line)
                    && !self.out.ends_with("\n\n")
                {
                    self.out.push('\n');
                }
            }

            self.comments
                .emit_leading(sp.start, emitted_any, self.indent, &mut self.out);

            match item {
                TopItem::Use(u) => {
                    self.write_indent();
                    self.format_use(u);
                    i += 1;
                }
                TopItem::TypeAlias(ta) => {
                    self.write_indent();
                    self.format_type_alias(ta);
                    i += 1;
                }
                TopItem::Binding(b) => {
                    self.write_indent();
                    self.format_binding(b);
                    i += 1;
                }
                TopItem::Struct(s) => {
                    self.write_indent();
                    self.format_struct(s);
                    i += 1;
                }
                TopItem::Enum(e) => {
                    let mut methods = Vec::new();
                    let mut j = i + 1;
                    while j < prog.items.len() {
                        if let TopItem::Func(f) = &prog.items[j]
                            && f.span.start >= e.span.start
                            && f.span.end <= e.span.end
                        {
                            methods.push(f);
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    self.write_indent();
                    self.format_enum(e, &methods);
                    i = j;
                }
                TopItem::Interface(iface) => {
                    self.write_indent();
                    self.format_interface(iface);
                    i += 1;
                }
                TopItem::Extend(ext) => {
                    self.write_indent();
                    self.format_extend(ext);
                    i += 1;
                }
                TopItem::Func(f) => {
                    self.write_indent();
                    self.format_func(f, false);
                    i += 1;
                }
            }

            let end_line = self.line_of_offset(sp.end);
            self.comments.emit_trailing_on_line(end_line, &mut self.out);
            self.out.push('\n');
            self.comments.last_line = self.comments.last_line.max(end_line);
            emitted_any = true;
            prev_was_use = is_use;
        }

        if emitted_any
            && let Some(next_c) = self.comments.comments.get(self.comments.next)
            && self
                .comments
                .has_blank_between(self.comments.last_line, next_c.line)
            && !self.out.ends_with("\n\n")
        {
            self.out.push('\n');
        }
        self.comments
            .emit_all_remaining(self.indent, emitted_any, &mut self.out);
    }

    fn format_use(&mut self, u: &UseDecl) {
        if u.is_pub {
            self.out.push_str("pub ");
        }
        self.out.push_str("use ");
        self.out.push_str(&u.path.join("."));
        match &u.kind {
            UseKind::Path { alias } => {
                if let Some(a) = alias {
                    self.out.push_str(" as ");
                    self.out.push_str(a);
                }
            }
            UseKind::Glob => self.out.push_str(".*"),
            UseKind::Group(items) => {
                self.out.push_str(".{");
                for (i, it) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.out.push_str(&it.name);
                    if let Some(a) = &it.alias {
                        self.out.push_str(" as ");
                        self.out.push_str(a);
                    }
                }
                self.out.push('}');
            }
        }
    }

    fn format_type_alias(&mut self, ta: &TypeAliasDecl) {
        if ta.is_pub {
            self.out.push_str("pub ");
        }
        self.out.push_str("type ");
        self.out.push_str(&ta.name);
        self.format_generic_params(&ta.generics);
        self.out.push_str(" = ");
        self.format_type_ref(&ta.target);
    }

    pub(crate) fn format_binding(&mut self, b: &BindingStmt) {
        if b.is_pub {
            self.out.push_str("pub ");
        }
        self.out.push_str(match b.mutability {
            Mutability::Val => "val ",
            Mutability::Var => "var ",
        });
        self.out.push_str(&b.name);
        if let Some(ty) = &b.ty {
            self.out.push_str(": ");
            self.format_type_ref(ty);
        }
        if let Some(init) = &b.init {
            self.out.push_str(" = ");
            self.format_expr(init, false);
        } else if let Some(ext) = &b.extern_link {
            self.format_extern_link(ext);
        }
    }

    fn format_extern_link(&mut self, ext: &crate::ast::ExternLink) {
        if ext.dyna_dep.is_some() {
            self.out.push_str(" extern dyna \"");
        } else {
            self.out.push_str(" extern \"");
        }
        super::expr::escape_tril_string_chunk(&ext.symbol, &mut self.out);
        let _ = write!(self.out, "\" {}", ext.abi_fingerprint);
    }

    fn format_implements(&mut self, implements: &[TypeRef]) {
        if implements.is_empty() {
            return;
        }
        self.out.push_str(" : ");
        for (i, imp) in implements.iter().enumerate() {
            if i > 0 {
                self.out.push_str(" + ");
            }
            self.format_type_ref(imp);
        }
    }

    fn format_field_decl(&mut self, f: &FieldDecl) {
        if f.is_pub {
            self.out.push_str("pub ");
        }
        self.out.push_str(match f.mutability {
            Mutability::Val => "val ",
            Mutability::Var => "var ",
        });
        self.out.push_str(&f.name);
        self.out.push_str(": ");
        self.format_type_ref(&f.ty);
    }

    fn format_struct(&mut self, s: &StructDecl) {
        if s.is_pub {
            self.out.push_str("pub ");
        }
        self.out.push_str("struct ");
        self.out.push_str(&s.name);
        self.format_generic_params(&s.generics);
        self.format_implements(&s.implements);
        let has_comments = self.comments.has_comment_in_span(s.span);
        if s.fields.is_empty() && s.methods.is_empty() && !has_comments {
            self.out.push_str(" {}");
            return;
        }
        self.out.push_str(" {\n");
        self.comments.last_line = s.span.line;
        self.indent += 1;
        for f in &s.fields {
            self.comments
                .emit_leading(f.span.start, false, self.indent, &mut self.out);
            self.write_indent();
            self.format_field_decl(f);
            let end_line = self.line_of_offset(f.span.end);
            self.comments.emit_trailing_on_line(end_line, &mut self.out);
            self.out.push('\n');
            self.comments.last_line = self.comments.last_line.max(end_line);
        }
        for (mi, m) in s.methods.iter().enumerate() {
            if (!s.fields.is_empty() || mi > 0) && !self.out.ends_with("\n\n") {
                self.out.push('\n');
            }
            self.comments.emit_leading(
                m.span.start,
                !s.fields.is_empty() || mi > 0,
                self.indent,
                &mut self.out,
            );
            self.write_indent();
            self.format_func(m, false);
            let end_line = self.line_of_offset(m.span.end);
            self.comments.emit_trailing_on_line(end_line, &mut self.out);
            self.out.push('\n');
            self.comments.last_line = self.comments.last_line.max(end_line);
        }
        self.comments
            .emit_leading(s.span.end, true, self.indent, &mut self.out);
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn format_enum_variant(&mut self, v: &EnumVariantDecl) {
        self.out.push_str(&v.name);
        if !v.fields.is_empty() {
            self.out.push('(');
            for (i, f) in v.fields.iter().enumerate() {
                if i > 0 {
                    self.out.push_str(", ");
                }
                self.format_field_decl(f);
            }
            self.out.push(')');
        }
    }

    fn format_enum(&mut self, e: &EnumDecl, methods: &[&FuncDecl]) {
        if e.is_pub {
            self.out.push_str("pub ");
        }
        self.out.push_str("enum ");
        self.out.push_str(&e.name);
        self.format_generic_params(&e.generics);
        self.format_implements(&e.implements);
        let has_comments = self.comments.has_comment_in_span(e.span);
        if e.variants.is_empty() && methods.is_empty() && !has_comments {
            self.out.push_str(" {}");
            return;
        }
        self.out.push_str(" {\n");
        self.comments.last_line = e.span.line;
        self.indent += 1;
        for v in &e.variants {
            self.comments
                .emit_leading(v.span.start, false, self.indent, &mut self.out);
            self.write_indent();
            self.format_enum_variant(v);
            let end_line = self.line_of_offset(v.span.end);
            self.comments.emit_trailing_on_line(end_line, &mut self.out);
            self.out.push('\n');
            self.comments.last_line = self.comments.last_line.max(end_line);
        }
        for (mi, m) in methods.iter().enumerate() {
            if (!e.variants.is_empty() || mi > 0) && !self.out.ends_with("\n\n") {
                self.out.push('\n');
            }
            self.comments.emit_leading(
                m.span.start,
                !e.variants.is_empty() || mi > 0,
                self.indent,
                &mut self.out,
            );
            self.write_indent();
            self.format_enum_method(m, e.generics.len());
            let end_line = self.line_of_offset(m.span.end);
            self.comments.emit_trailing_on_line(end_line, &mut self.out);
            self.out.push('\n');
            self.comments.last_line = self.comments.last_line.max(end_line);
        }
        self.comments
            .emit_leading(e.span.end, true, self.indent, &mut self.out);
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn format_interface(&mut self, iface: &InterfaceDecl) {
        if iface.is_pub {
            self.out.push_str("pub ");
        }
        self.out.push_str("interface ");
        self.out.push_str(&iface.name);
        self.format_generic_params(&iface.generics);
        self.format_implements(&iface.supers);
        let has_comments = self.comments.has_comment_in_span(iface.span);
        if iface.methods.is_empty() && !has_comments {
            self.out.push_str(" {}");
            return;
        }
        self.out.push_str(" {\n");
        self.comments.last_line = iface.span.line;
        self.indent += 1;
        for m in &iface.methods {
            self.comments
                .emit_leading(m.span.start, false, self.indent, &mut self.out);
            self.write_indent();
            self.format_iface_method(m);
            let end_line = self.line_of_offset(m.span.end);
            self.comments.emit_trailing_on_line(end_line, &mut self.out);
            self.out.push('\n');
            self.comments.last_line = self.comments.last_line.max(end_line);
        }
        self.comments
            .emit_leading(iface.span.end, true, self.indent, &mut self.out);
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn format_iface_method(&mut self, m: &InterfaceMethodSig) {
        self.out.push_str("func ");
        self.out.push_str(&m.name);
        self.format_generic_params(&m.generics);
        self.format_params(m.self_param, &m.params);
        self.out.push_str(" -> ");
        self.format_type_ref(&m.return_type);
        if let Some(body) = &m.body {
            self.out.push(' ');
            self.format_block(body, true);
        }
    }

    fn format_extend(&mut self, ext: &ExtendDecl) {
        if ext.is_pub {
            self.out.push_str("pub ");
        }
        self.out.push_str("extend");
        self.format_generic_params(&ext.generics);
        self.out.push(' ');
        self.format_type_ref(&ext.target);
        self.out.push_str(" : ");
        self.format_type_ref(&ext.iface);
        let has_comments = self.comments.has_comment_in_span(ext.span);
        if ext.methods.is_empty() && !has_comments {
            self.out.push_str(" {}");
            return;
        }
        self.out.push_str(" {\n");
        self.comments.last_line = ext.span.line;
        self.indent += 1;
        for (mi, m) in ext.methods.iter().enumerate() {
            if mi > 0 && !self.out.ends_with("\n\n") {
                self.out.push('\n');
            }
            self.comments
                .emit_leading(m.span.start, mi > 0, self.indent, &mut self.out);
            self.write_indent();
            self.format_func(m, true);
            let end_line = self.line_of_offset(m.span.end);
            self.comments.emit_trailing_on_line(end_line, &mut self.out);
            self.out.push('\n');
            self.comments.last_line = self.comments.last_line.max(end_line);
        }
        self.comments
            .emit_leading(ext.span.end, true, self.indent, &mut self.out);
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn format_enum_method(&mut self, f: &FuncDecl, strip_enum_generics: usize) {
        if f.is_pub {
            self.out.push_str("pub ");
        }
        self.out.push_str("func ");
        self.out.push_str(&f.name);
        let method_generics = &f.generics[strip_enum_generics.min(f.generics.len())..];
        self.format_generic_params(method_generics);
        self.format_params(f.self_param, &f.params);
        self.out.push_str(" -> ");
        self.format_type_ref(&f.return_type);
        if let Some(ext) = &f.extern_link {
            self.format_extern_link(ext);
        } else {
            self.out.push(' ');
            self.format_block(&f.body, true);
        }
    }

    pub(crate) fn format_func(&mut self, f: &FuncDecl, inside_extend: bool) {
        if f.is_pub && !inside_extend {
            self.out.push_str("pub ");
        }
        self.out.push_str("func");
        let (leading, trailing) = if let Some(recv) = &f.receiver
            && !f.generics.is_empty()
        {
            let mut recv_names = HashSet::new();
            collect_type_names(recv, &mut recv_names);
            let split_at = f
                .generics
                .iter()
                .rposition(|gp| recv_names.contains(generic_param_name(gp)))
                .map_or(0, |idx| idx + 1);
            f.generics.split_at(split_at)
        } else {
            (&[][..], f.generics.as_slice())
        };
        self.format_generic_params(leading);
        self.out.push(' ');
        if let Some(recv) = &f.receiver {
            self.format_type_ref(recv);
            self.out.push('.');
        }
        self.out.push_str(&f.name);
        self.format_generic_params(trailing);
        self.format_params(f.self_param, &f.params);
        self.out.push_str(" -> ");
        self.format_type_ref(&f.return_type);
        if let Some(ext) = &f.extern_link {
            self.format_extern_link(ext);
        } else {
            self.out.push(' ');
            self.format_block(&f.body, true);
        }
    }

    fn format_params(&mut self, self_param: Option<SelfParam>, params: &[Param]) {
        self.out.push('(');
        let mut need_comma = false;
        if let Some(sp) = self_param {
            self.out.push_str(match sp {
                SelfParam::Val => "self",
                SelfParam::Var => "var self",
                SelfParam::Move => "move self",
            });
            need_comma = true;
        }
        for p in params {
            if need_comma {
                self.out.push_str(", ");
            }
            need_comma = true;
            match p.mode {
                ParamMode::Val => {}
                ParamMode::Var => self.out.push_str("var "),
                ParamMode::Move => self.out.push_str("move "),
            }
            if p.is_variadic {
                self.out.push_str("...");
            }
            self.out.push_str(&p.name);
            self.out.push_str(": ");
            self.format_type_ref(&p.ty);
        }
        self.out.push(')');
    }
}
