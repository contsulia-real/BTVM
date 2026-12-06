//! LL + Pratt parser for Tril v0.1 (§2.3–§2.6).

use crate::ast::*;
use crate::diag::CompileError;
use crate::lexer::{Kw, Token, TokenKind};
use crate::span::Span;

mod decl;
mod expr;
mod stmt;
use expr::{assign_op, expr_to_assign_target, pattern_span, stmt_span};

pub fn parse(tokens: Vec<Token>) -> Result<Program, CompileError> {
    let mut parser = Parser {
        tokens,
        pos: 0,
        allow_tlib_extern: false,
    };
    parser.parse_program()
}

pub fn parse_tlib_stub(tokens: Vec<Token>) -> Result<Program, CompileError> {
    let mut parser = Parser {
        tokens,
        pos: 0,
        allow_tlib_extern: true,
    };
    parser.parse_program()
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    allow_tlib_extern: bool,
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

    fn expect_method_name(&mut self, msg: &str) -> Result<(String, Span), CompileError> {
        match &self.peek().kind {
            TokenKind::Ident(_) => self.expect_ident(msg),
            TokenKind::Kw(Kw::Add) => Ok(("add".into(), self.advance().span)),
            TokenKind::Kw(Kw::Sub) => Ok(("sub".into(), self.advance().span)),
            TokenKind::Kw(Kw::Mul) => Ok(("mul".into(), self.advance().span)),
            TokenKind::Kw(Kw::Div) => Ok(("div".into(), self.advance().span)),
            TokenKind::Kw(Kw::Mod) => Ok(("mod".into(), self.advance().span)),
            TokenKind::Kw(Kw::Extend) => Ok(("extend".into(), self.advance().span)),
            _ => Err(CompileError::new(self.peek().span, msg)),
        }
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
        assert!(
            parse(
                tokenize("struct BadM { var x: i9, var func bump() -> unit { self.x += 1 } }")
                    .unwrap()
            )
            .is_err()
        );
        // Same-line struct without comma must fail
        assert!(parse(tokenize("struct Bad { val a: i9 val b: i9 }").unwrap()).is_err());
        // Control header struct literal without parens stops at '{' and fails expecting '}' / body
        assert!(
            parse(
                tokenize("func main() -> i27 { if Color { hue: 0 } == 0 { return 1 }; return 0 }")
                    .unwrap()
            )
            .is_err()
        );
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
