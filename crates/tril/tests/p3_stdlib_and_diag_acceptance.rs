#[path = "support/memory_host.rs"]
mod memory_host;

use btvm::host::MemoryHost;
use btvm::vm::ExecState;
use memory_host::execute_with_mem;
use std::ffi::OsString;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

fn run_ok(src: &str) -> (i64, Vec<u8>, Vec<u8>) {
    let (code, state, capture, tasm) = execute_with_mem(src, MemoryHost::new);
    assert_eq!(state, ExecState::Halted, "VM did not halt:\n{tasm}");
    (code, capture.stdout, capture.stderr)
}

#[test]
fn std_option_supports_copy_and_move_values_and_cross_module_methods() {
    let src = r#"
        use std.io.println
        use std.option.Option
        use std.str

        func main() -> Result<i27, Error> {
            a: Option<i27> = Option<i27>.Some(42)
            b: Option<i27> = Option<i27>.None
            if !a.is_some or b.is_some or !b.is_none {
                return Ok(1)
            }
            va: i27 = a.unwrap_or(0)
            vb: i27 = b.unwrap_or(99)

            // Move type inside Option<string>
            sa: Option<string> = Option<string>.Some("tril".clone)
            sb: Option<string> = Option<string>.None
            ra: string = (move sa).unwrap_or("fallback")
            rb: string = (move sb).unwrap_or("empty")

            // Calling `.is_some` / `.unwrap_or` on `Option<i27>` returned by `std.str.find`
            // without importing `std.option` directly works transparently.
            hay: string = "hello balanced ternary"
            idx: i27 = hay.find("balanced").unwrap_or(-1)
            miss_res: Result<i27, Error> = hay.find("missing").ok_or(Error { code: -5 })
            miss_code: i27 = match miss_res {
                Ok(_v) -> 0
                Err(e) -> e.code
            }

            // Re-test without explicit Option import via another program in separate test below
            println("${va},${vb},${ra},${rb},${idx},${miss_code}")
            return Ok(0)
        }
    "#;
    let (code, stdout, stderr) = run_ok(src);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    assert_eq!(stdout, b"42,99,tril,empty,6,-5\n");

    // Verify `Option<i27>` methods work on `str.find` return value even when `std.option` is NOT imported.
    let src_no_import = r#"
        use std.str
        func main() -> i27 {
            s: string = "abc_def"
            if !s.find("_").is_some { return 1 }
            return s.find("def").unwrap_or(-1)
        }
    "#;
    let (code2, _, _) = run_ok(src_no_import);
    assert_eq!(code2, 4);
}

#[test]
fn std_math_integer_and_hardware_btf_float_ops() {
    let src = r#"
        use std.io.println
        use std.math

        func main() -> i27 {
            if math.abs(-17) != 17 or math.abs(17) != 17 { return 1 }
            if math.min(3, -5) != -5 or math.max(3, -5) != 3 { return 2 }
            if math.clamp(-2, 0, 10) != 0 or math.clamp(15, 0, 10) != 10 or math.clamp(4, 0, 10) != 4 { return 3 }
            if math.sign(-9) != 0t- or math.sign(0) != 0t0 or math.sign(9) != 0t+ { return 4 }
            if math.pow(3, 0) != 1 or math.pow(3, 5) != 243 or math.pow(-2, 3) != -8 or math.pow(5, -1) != 0 { return 5 }
            if math.gcd(54, -24) != 6 or math.lcm(12, 18) != 36 or math.lcm(0, 9) != 0 { return 6 }

            f_neg: f54 = -9.0
            if math.abs_f54(f_neg) != 9.0 { return 7 }
            f27_neg: f27 = -4.0
            if math.sqrt_f27(math.abs_f27(f27_neg)) != 2.0 { return 8 }
            if math.sqrt_f54(9.0) != 3.0 { return 9 }

            nan_v: f54 = 0.0 / 0.0
            inf_v: f54 = 1.0 / 0.0
            ninf_v: f54 = -1.0 / 0.0
            if !math.is_nan_f54(nan_v) or math.is_finite_f54(nan_v) { return 10 }
            if !math.is_inf_f54(inf_v) or !math.is_inf_f54(ninf_v) or math.is_finite_f54(inf_v) { return 11 }
            if !math.is_finite_f54(math.PI) or math.fclass_f54(0.0) != 0 { return 12 }
            if math.min_f54(nan_v, 2.5) != 2.5 or math.max_f54(2.5, nan_v) != 2.5 { return 13 }
            if math.clamp_f54(5.0, 1.0, 3.0) != 3.0 { return 14 }

            if math.floor_f54(2.75) != 2.0 or math.floor_f54(-2.25) != -3.0 or math.floor_f54(-2.0) != -2.0 { return 15 }
            if math.ceil_f54(2.25) != 3.0 or math.ceil_f54(-2.75) != -2.0 or math.ceil_f54(2.0) != 2.0 { return 16 }

            println("${math.gcd(48, 18)}|${math.sqrt_f54(16.0)}|${math.floor_f54(-1.5)}")
            return 0
        }
    "#;
    let (code, stdout, stderr) = run_ok(src);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    assert_eq!(stdout, b"6|4.0|-2.0\n");
}

#[test]
fn std_str_operations_parsing_edge_cases_and_raii() {
    let src = r#"
        use std.io.println
        use std.str
        use std.sys

        func probe(addr: i27) -> i27 {
            var req: vec<i27, 5> = [10, 99, addr, 1, 0]
            unsafe { asm { SYSCALL [req], [req] } }
            return req[0]
        }

        var temp_addr: i27 = 0

        func make_and_drop_trimmed() -> Result<i27, Error> {
            t: string = "  hi  ".trim()?
            temp_addr = t.data_addr
            if t != "hi" { return Ok(1) }
            return Ok(0)
        }

        func main() -> Result<i27, Error> {
            s: string = "  Hello, Tril-World! \n"
            if !s.starts_with("  He") or s.ends_with("xyz") { return Ok(1) }
            if !s.contains("Tril") or s.contains("Rust") { return Ok(2) }
            if s.find("Tril").unwrap_or(-1) != 9 { return Ok(3) }

            trimmed: string = s.trim()?
            ts: string = s.trim_start()?
            te: string = s.trim_end()?
            if trimmed != "Hello, Tril-World!" or !ts.starts_with("Hello") or !te.ends_with("!") {
                return Ok(4)
            }

            part: string = trimmed.slice(7, 11)?
            empty_part: string = trimmed.slice(3, 3)?
            if part != "Tril" or !empty_part.is_empty { return Ok(5) }

            low: string = "AbC-123!".to_ascii_lower()?
            up: string = low.to_ascii_upper()?
            rep: string = "ha".repeat(3)?
            if low != "abc-123!" or up != "ABC-123!" or rep != "hahaha" { return Ok(6) }
            if "abc".repeat(0)? != "" { return Ok(7) }

            parts: list<string> = ",a,,b,".split(",")?
            if parts.len != 5 or parts[0] != "" or parts[1] != "a" or parts[2] != "" or parts[3] != "b" or parts[4] != "" {
                return Ok(8)
            }
            joined: string = str.join(parts, "|")?
            replaced: string = "foo-bar-foo".replace("foo", "baz")?
            if joined != "|a||b|" or replaced != "baz-bar-baz" { return Ok(9) }

            p1: i27 = "0".parse_i27()?
            p2: i27 = "+42".parse_i27()?
            p3: i27 = "-3812798742493".parse_i27()?
            p4: i27 = "3812798742493".parse_i27()?
            if p1 != 0 or p2 != 42 or p3 != -3812798742493 or p4 != 3812798742493 { return Ok(10) }

            ov1: i27 = match "3812798742494".parse_i27() { Ok(_v) -> 0, Err(e) -> e.code }
            ov2: i27 = match "-3812798742494".parse_i27() { Ok(_v) -> 0, Err(e) -> e.code }
            bad1: i27 = match "12x".parse_i27() { Ok(_v) -> 0, Err(e) -> e.code }
            bad2: i27 = match "a".split("") { Ok(_v) -> 0, Err(e) -> e.code }
            bad3: i27 = match "a".slice(-1, 1) { Ok(_v) -> 0, Err(e) -> e.code }
            if ov1 != sys.EOVERFLOW or ov2 != sys.EOVERFLOW { return Ok(11) }
            if bad1 != sys.EINVAL or bad2 != sys.EINVAL or bad3 != sys.EINVAL { return Ok(12) }

            if make_and_drop_trimmed()? != 0 { return Ok(13) }
            if probe(temp_addr) != sys.EFAULT { return Ok(14) }

            println("${trimmed}|${replaced}|${p4}")
            return Ok(0)
        }
    "#;
    let (code, stdout, stderr) = run_ok(src);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    assert_eq!(stdout, b"Hello, Tril-World!|baz-bar-baz|3812798742493\n");
}

#[test]
fn std_collections_string_map_and_int_map_copy_and_move() {
    let src = r#"
        use std.collections
        use std.collections.{IntMap, StringMap}
        use std.io.println

        func main() -> Result<i27, Error> {
            sm: StringMap<i27> = StringMap<i27>.new()
            if !sm.is_empty or sm.len != 0 { return Ok(1) }

            // Insert 30 keys to force multiple hash bucket expansions (16 -> 32 -> 64).
            var i: i27 = 0
            while i < 30 {
                added: bool = sm.insert("k${i}", i * 10)?
                if !added { return Ok(2) }
                i += 1
            }
            if sm.len != 30 { return Ok(3) }

            // Replace existing key and check return value `false`.
            replaced: bool = sm.insert("k15", 999)?
            if replaced or sm.len != 30 { return Ok(4) }
            if sm.get("k15").unwrap_or(-1) != 999 or sm.get_or("k7", -1) != 70 { return Ok(5) }
            if !sm.contains("k29") or sm.contains("nope") or sm.get("nope").is_some { return Ok(6) }

            // Remove middle, last, and missing entries, then re-insert into tombstones.
            if !sm.remove("k0") or !sm.remove("k29") or sm.remove("k0") { return Ok(7) }
            if sm.len != 28 or sm.contains("k0") or sm.contains("k29") { return Ok(8) }
            if sm.get("k15").unwrap_or(-1) != 999 or sm.get("k28").unwrap_or(-1) != 280 { return Ok(9) }
            if !sm.insert("k0", 1234)? or sm.get("k0").unwrap_or(-1) != 1234 { return Ok(10) }

            ks: list<string> = sm.keys()?
            if ks.len != 29 { return Ok(11) }
            sm.clear
            if !sm.is_empty or sm.contains("k15") { return Ok(12) }

            // Move value type `StringMap<string>`.
            dict: StringMap<string> = StringMap<string>.new()
            dict.insert("lang".clone, "Tril".clone)?
            dict.insert("vm".clone, "BTVM".clone)?
            dict.insert("lang".clone, "Tril v0.1".clone)?
            lang_v: string = collections.get_string(dict, "lang").unwrap_or("?")
            miss_v: string = collections.get_string(dict, "other").unwrap_or("none")
            if lang_v != "Tril v0.1" or miss_v != "none" { return Ok(13) }
            if !dict.remove("vm") or dict.len != 1 { return Ok(14) }

            // IntMap<i27> with negative/zero/positive keys and rehash.
            im: IntMap<i27> = IntMap<i27>.new()
            var j: i27 = -12
            while j <= 12 {
                im.insert(j, j * j)?
                j += 1
            }
            if im.len != 25 or im.get(-9).unwrap_or(-1) != 81 or im.get_or(99, -7) != -7 {
                return Ok(15)
            }
            if !im.remove(-9) or !im.remove(12) or im.contains(-9) { return Ok(16) }
            if im.get(0).unwrap_or(-1) != 0 or im.get(-12).unwrap_or(-1) != 144 { return Ok(17) }
            im_keys: list<i27> = im.keys()?
            if im_keys.len != 23 { return Ok(18) }

            println("${lang_v}|len=${im.len}")
            return Ok(0)
        }
    "#;
    let (code, stdout, stderr) = run_ok(src);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    assert_eq!(stdout, b"Tril v0.1|len=23\n");
}

#[test]
fn multi_file_diagnostics_point_to_exact_submodule_and_source_line() {
    // 1. In-memory multi-module check populates `file` and `source` for submodule errors.
    let err_mem = tril::check_modules(
        "use pkg.helper\nfunc main() -> i27 { return helper.ok() }",
        &[(
            "pkg.helper",
            "pub func ok() -> i27 {\n    val bad: i27 = \"oops\"\n    return bad\n}\n",
        )],
    )
    .unwrap_err();
    assert_eq!(err_mem.file(), Some("pkg/helper.tril"), "{err_mem}");
    let rendered = err_mem.render();
    assert!(rendered.contains(" --> pkg/helper.tril:2:20"), "{rendered}");
    assert!(rendered.contains("val bad: i27 = \"oops\""), "{rendered}");
    assert!(rendered.contains("^~~~~~"), "{rendered}");

    // 2. Real disk multi-file projects via `tric check` & `tric build` CLI.
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("btvm-tril-multimod-{}-{stamp}", std::process::id()));
    let pkg_dir = root.join("pkg");
    fs::create_dir_all(&pkg_dir).unwrap();

    let main_path = root.join("main.tril");
    let bad_parse_path = pkg_dir.join("bad_parse.tril");
    let bad_type_path = pkg_dir.join("bad_type.tril");
    let bad_cycle_a = pkg_dir.join("cyc_a.tril");
    let bad_cycle_b = pkg_dir.join("cyc_b.tril");

    // 2a. Parse error inside imported submodule.
    fs::write(
        &main_path,
        "use pkg.bad_parse\nfunc main() -> i27 { return 0 }\n",
    )
    .unwrap();
    fs::write(
        &bad_parse_path,
        "pub func broken( -> i27 {\n    return 1\n}\n",
    )
    .unwrap();
    let out_parse = std::process::Command::new(env!("CARGO_BIN_EXE_tric"))
        .args([
            OsString::from("check"),
            main_path.as_os_str().to_os_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(out_parse.status.code(), Some(1));
    let err_parse = String::from_utf8_lossy(&out_parse.stderr);
    assert!(
        err_parse.contains("bad_parse.tril:1:"),
        "expected submodule path in stderr:\n{err_parse}"
    );
    assert!(
        err_parse.contains("pub func broken( -> i27 {"),
        "{err_parse}"
    );
    assert!(!err_parse.contains("main.tril:"), "{err_parse}");

    // 2b. Type error inside imported submodule via `tric build`.
    fs::write(
        &main_path,
        "use pkg.bad_type\nfunc main() -> i27 { return bad_type.f() }\n",
    )
    .unwrap();
    fs::write(
        &bad_type_path,
        "pub func f() -> i27 {\n    wrong: i27 = true\n    return wrong\n}\n",
    )
    .unwrap();
    let tef_out = root.join("out.tef");
    let out_type = std::process::Command::new(env!("CARGO_BIN_EXE_tric"))
        .args([
            OsString::from("build"),
            main_path.as_os_str().to_os_string(),
            OsString::from("-o"),
            tef_out.as_os_str().to_os_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(out_type.status.code(), Some(1));
    let err_type = String::from_utf8_lossy(&out_type.stderr);
    assert!(err_type.contains("bad_type.tril:2:"), "{err_type}");
    assert!(err_type.contains("wrong: i27 = true"), "{err_type}");
    assert!(err_type.contains('^'), "{err_type}");

    // 2c. Circular `use` inside imported submodule points to the offending submodule's `use` line.
    fs::write(
        &main_path,
        "use pkg.cyc_a\nfunc main() -> i27 { return 0 }\n",
    )
    .unwrap();
    fs::write(
        &bad_cycle_a,
        "use pkg.cyc_b\npub func a() -> i27 { return 1 }\n",
    )
    .unwrap();
    fs::write(
        &bad_cycle_b,
        "use pkg.cyc_a\npub func b() -> i27 { return 2 }\n",
    )
    .unwrap();
    let out_cyc = std::process::Command::new(env!("CARGO_BIN_EXE_tric"))
        .args([
            OsString::from("check"),
            main_path.as_os_str().to_os_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(out_cyc.status.code(), Some(1));
    let err_cyc = String::from_utf8_lossy(&out_cyc.stderr);
    assert!(err_cyc.contains("cyc_b.tril:1:"), "{err_cyc}");
    assert!(err_cyc.contains("use pkg.cyc_a"), "{err_cyc}");

    let _ = fs::remove_dir_all(&root);
}
