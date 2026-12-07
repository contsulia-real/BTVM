use super::*;
use crate::module::{STD_MODULES, builtin_std_source};

fn assert_idempotent(label: &str, once: &str, twice: &str) {
    if once != twice {
        for (idx, (a, b)) in once.lines().zip(twice.lines()).enumerate() {
            if a != b {
                panic!(
                    "not idempotent on {label} at line {}:\n  once : {a:?}\n  twice: {b:?}",
                    idx + 1
                );
            }
        }
        panic!(
            "not idempotent on {label} (line count {} vs {})",
            once.lines().count(),
            twice.lines().count()
        );
    }
}

#[test]
fn formats_and_preserves_comments_idempotently() {
    let input = r#"// Top file comment
use   std.io.{  println ,  print  }
use std.option.Option

/// Struct doc comment
pub struct   Point {
    pub val x: i27 // x coord
    var y: i27
    /* inner method comment */
    pub func norm2(self) -> i27 {
        return self.x * self.x + self.y * self.y
    }
}

func helper(a: i27, b: i27) -> i27 {
    val pair = (a,)
    val opt = Option<i27>.Some(a)
    val sum = (a + b) * (a - b)
    val cmp_ok = (a < b) == (b > a)
    if (Point { x: 1, y: 2 }).x == 1 and cmp_ok {
        return match opt {
            Option<i27>.Some(v) -> v + sum + pair.0
            Option<i27>.None -> 0
        }
    } else {
        unsafe { asm { NOP } }
    }
    // dangling comment
    return 0
}
"#;
    let once = format_source(input).expect("format once");
    let twice = format_source(&once).expect("format twice");
    assert_idempotent("unit_sample", &once, &twice);
    assert!(once.contains("// Top file comment"));
    assert!(once.contains("/// Struct doc comment"));
    assert!(once.contains("// x coord"));
    assert!(once.contains("/* inner method comment */"));
    assert!(once.contains("// dangling comment"));
    assert!(once.contains("(a,)"));
    assert!(once.contains("(a < b) == (b > a)"));
    assert!(once.contains("if (Point { x: 1, y: 2 }).x == 1 and cmp_ok"));
}

#[test]
fn formats_all_17_stdlib_modules_idempotently_and_preserves_comments() {
    for name in STD_MODULES {
        let key = vec!["std".to_string(), (*name).to_string()];
        let orig = builtin_std_source(&key).unwrap();
        let formatted = format_source(orig)
            .unwrap_or_else(|e| panic!("failed to format std.{name}: {}", e.render()));
        let twice = format_source(&formatted)
            .unwrap_or_else(|e| panic!("failed to re-format std.{name}: {}", e.render()));
        assert_idempotent(&format!("std.{name}"), &formatted, &twice);

        let orig_tokens = lexer::tokenize(orig).unwrap();
        let (orig_comments, _) = scan_comments_and_blanks(orig, &orig_tokens);
        let fmt_tokens = lexer::tokenize(&formatted).unwrap();
        let (fmt_comments, _) = scan_comments_and_blanks(&formatted, &fmt_tokens);
        assert_eq!(
            orig_comments.len(),
            fmt_comments.len(),
            "comment count mismatch on std.{name}: orig={} fmt={}",
            orig_comments.len(),
            fmt_comments.len()
        );
        for (a, b) in orig_comments.iter().zip(fmt_comments.iter()) {
            assert_eq!(a.text, b.text, "comment text altered in std.{name}");
        }
    }
}

#[test]
fn rejects_syntax_errors_cleanly() {
    assert!(format_source("func broken( { }").is_err());
    assert_eq!(format_source("   \n\n  ").unwrap(), "");
}
