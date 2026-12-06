use super::*;

#[test]
fn ellipsis_and_member_dot() {
    let tokens = tokenize("...x.y").unwrap();
    assert_eq!(tokens[0].kind, TokenKind::Ellipsis);
    assert_eq!(tokens[2].kind, TokenKind::Dot);
    let range_tokens = tokenize("0..10..=20").unwrap();
    assert_eq!(range_tokens[1].kind, TokenKind::DotDot);
    assert_eq!(range_tokens[3].kind, TokenKind::DotDotEq);
}

#[test]
fn greedy_0t_and_context_newlines() {
    // `0t++` is a single greedy 2-trit literal; `0t+ + 1` splits into 1-trit literal `+` 1.
    let t1 = tokenize("val x = 0t++\nval y = (0t+\n+ 1)").unwrap();
    assert!(t1.iter().any(|t| matches!(
        &t.kind,
        TokenKind::TritLit {
            raw,
            single_trit: false
        } if raw == "++"
    )));
    // Inside parens, newlines are suppressed!
    let paren_idx = t1.iter().position(|t| t.kind == TokenKind::LParen).unwrap();
    let rparen_idx = t1.iter().position(|t| t.kind == TokenKind::RParen).unwrap();
    assert!(
        t1[paren_idx..=rparen_idx]
            .iter()
            .all(|t| t.kind != TokenKind::Newline)
    );
    assert!(matches!(
        &t1[paren_idx + 1].kind,
        TokenKind::TritLit {
            raw,
            single_trit: true
        } if raw == "+"
    ));
    assert_eq!(t1[paren_idx + 2].kind, TokenKind::Plus);
}

#[test]
fn rejects_invalid_escapes_and_underscores() {
    assert!(tokenize("100__0").is_err());
    assert!(tokenize("0t+_").is_err());
    assert!(tokenize("0t+__0").is_err());
    assert!(tokenize("'bad\\q'").is_err());
    assert!(tokenize("'line\nbreak'").is_err());
}

#[test]
fn lexes_pub_keyword_and_raw_asm_block() {
    let toks = tokenize(
        "pub func f() -> unit { unsafe { asm { ADD.27 [x], [a], [b], 1 ; } comment\n SYSCALL [resp], [req] } }",
    )
    .unwrap();
    assert!(matches!(toks[0].kind, TokenKind::Kw(Kw::Pub)));
    assert!(toks.iter().any(|t| matches!(
        &t.kind,
        TokenKind::AsmBody(raw) if raw.contains("ADD.27 [x]") && raw.contains("SYSCALL [resp]")
    )));
    assert!(tokenize("asm { ADD.27 [x], [a], [b], 1").is_err());
}
