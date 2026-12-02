#[path = "support/memory_host.rs"]
mod memory_host;

use btvm::host::MemoryHost;
use btvm::vm::{ExecState, Vm};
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
fn secondary_notes_point_to_previous_borrow_move_and_duplicate_sites() {
    // 1. Borrow conflict note
    let borrow_src = r#"
        func main() -> i27 {
            var xs = list<i27>.new()
            xs.push(1)
            for item in xs {
                xs.push(item)
            }
            return 0
        }
    "#;
    let err_borrow = tril::check(borrow_src).unwrap_err();
    let r_borrow = err_borrow.render_with_fallback("borrow.tril", Some(borrow_src));
    assert!(r_borrow.contains("error: cannot"), "{r_borrow}");
    assert!(
        r_borrow.contains("note: previous borrow (for loop) started here"),
        "{r_borrow}"
    );
    assert!(r_borrow.contains("for item in xs"), "{r_borrow}");

    // 2. Live interface view conflict note
    let view_src = r#"
        interface Show {
            func value(self) -> i27
        }
        struct Boxed: Show {
            var x: i27
            pub func value(self) -> i27 { return self.x }
        }
        func main() -> i27 {
            var b = Boxed { x: 1 }
            v: Show = b as Show
            b.x = 2
            return v.value()
        }
    "#;
    let err_view = tril::check(view_src).unwrap_err();
    let r_view = err_view.render_with_fallback("view.tril", Some(view_src));
    assert!(
        r_view.contains("borrowed by a live interface view"),
        "{r_view}"
    );
    assert!(
        r_view.contains("note: live interface view 'v' declared here"),
        "{r_view}"
    );
    assert!(r_view.contains("v: Show = b as Show"), "{r_view}");

    // 3. Use-after-move note
    let move_src = r#"
        use std.io.println
        func main() -> i27 {
            val a = "hello".clone
            val b = a
            println(a)
            return b.len
        }
    "#;
    let err_move = tril::check(move_src).unwrap_err();
    let r_move = err_move.render_with_fallback("move.tril", Some(move_src));
    assert!(r_move.contains("use of moved variable 'a'"), "{r_move}");
    assert!(
        r_move.contains("note: value 'a' was moved here"),
        "{r_move}"
    );
    assert!(r_move.contains("val b = a"), "{r_move}");

    // 4. Duplicate local declaration note
    let dup_local = r#"
        func main() -> i27 {
            val dup = 1
            val dup = 2
            return dup
        }
    "#;
    let err_dup = tril::check(dup_local).unwrap_err();
    let r_dup = err_dup.render_with_fallback("dup.tril", Some(dup_local));
    assert!(r_dup.contains("duplicate declaration 'dup'"), "{r_dup}");
    assert!(
        r_dup.contains("note: previous declaration of 'dup' here"),
        "{r_dup}"
    );

    // 5. Duplicate struct field note
    let dup_field = r#"
        struct Pair {
            x: i27
            x: i27
        }
        func main() -> i27 { return 0 }
    "#;
    let err_field = tril::check(dup_field).unwrap_err();
    let r_field = err_field.render_with_fallback("pair.tril", Some(dup_field));
    assert!(
        r_field.contains("duplicate field 'x' in struct 'Pair'"),
        "{r_field}"
    );
    assert!(
        r_field.contains("note: previous field 'x' declared here"),
        "{r_field}"
    );
}

#[test]
fn multi_error_collection_reports_all_errors_across_functions_and_modules() {
    let main_src = concat!(
        "use pkg.helper\n",
        "func first_bad() -> i27 {\n",
        "    x: i27 = \"str\"\n",
        "    return x\n",
        "}\n",
        "func main() -> i27 {\n",
        "    return first_bad() + helper.helper_bad()\n",
        "}\n",
    );
    let helper_src = concat!(
        "pub func helper_bad() -> i27 {\n",
        "    y: bool = 123\n",
        "    return 0\n",
        "}\n",
        "pub func another_bad() -> i27 {\n",
        "    val z = missing_ident\n",
        "    return z\n",
        "}\n",
    );

    let err = tril::check_modules(main_src, &[("pkg.helper", helper_src)]).unwrap_err();
    assert_eq!(err.error_count(), 3, "expected 3 errors:\n{}", err.render());
    assert_eq!(err.related_errors().len(), 2);
    let rendered = err.render();
    assert!(rendered.contains("pkg/helper.tril:"), "{rendered}");
    assert!(rendered.contains("<entry>:"), "{rendered}");
    assert!(rendered.contains("y: bool = 123"), "{rendered}");
    assert!(rendered.contains("missing_ident"), "{rendered}");
    assert!(rendered.contains("x: i27 = \"str\""), "{rendered}");
    assert!(
        rendered.contains("error: aborting due to 3 previous errors"),
        "{rendered}"
    );

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("btvm-tril-multierr-{}-{stamp}", std::process::id()));
    let pkg_dir = root.join("pkg");
    fs::create_dir_all(&pkg_dir).unwrap();
    let main_path = root.join("main.tril");
    let helper_path = pkg_dir.join("helper.tril");
    fs::write(&main_path, main_src).unwrap();
    fs::write(&helper_path, helper_src).unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_tric"))
        .args([
            OsString::from("check"),
            main_path.as_os_str().to_os_string(),
        ])
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&root);

    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("helper.tril:2:"), "{stderr}");
    assert!(stderr.contains("main.tril:3:"), "{stderr}");
    assert!(
        stderr.contains("error: aborting due to 3 previous errors"),
        "{stderr}"
    );
}

#[test]
fn std_collections_sets_cover_string_and_int_sets() {
    let src = r#"
        use std.io.println
        use std.collections.{StringSet, IntSet}

        func main() -> Result<i27, Error> {
            var ss = StringSet.new()
            if !ss.is_empty { return Ok(1) }
            if !(ss.insert("alpha")?) { return Ok(2) }
            if ss.insert("alpha")? { return Ok(3) }
            if !ss.contains("alpha") or ss.contains("beta") { return Ok(4) }

            var k: i27 = 0
            while k < 30 {
                val label = "key_${k}"
                if !(ss.insert(move label)?) { return Ok(5) }
                k += 1
            }
            if ss.len != 31 { return Ok(6) }
            if !ss.remove("key_7") or ss.remove("key_7") { return Ok(7) }
            if ss.contains("key_7") or !ss.contains("key_29") { return Ok(8) }
            val s_vals = ss.values()?
            if s_vals.len != 30 { return Ok(9) }
            ss.clear
            if !ss.is_empty or ss.len != 0 { return Ok(10) }

            var iset = IntSet.new()
            var n: i27 = -10
            while n < 25 {
                if !(iset.insert(n)?) { return Ok(11) }
                n += 1
            }
            if iset.insert(0)? { return Ok(12) }
            if !iset.contains(-10) or !iset.contains(24) or iset.contains(99) { return Ok(13) }
            if !iset.remove(-5) or iset.contains(-5) { return Ok(14) }
            val i_vals = iset.values()?
            if i_vals.len != 34 { return Ok(15) }
            iset.clear
            if !iset.is_empty { return Ok(16) }

            println("sets-ok")
            return Ok(0)
        }
    "#;
    let (code, stdout, stderr) = run_ok(src);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    assert_eq!(stdout, b"sets-ok\n");
}

#[test]
fn std_algo_sorting_searching_and_extremes() {
    let src = r#"
        use std.io.println
        use std.algo
        use std.math

        func main() -> Result<i27, Error> {
            // Empty and single-element lists
            var empty_i = list<i27>.new()
            algo.sort_i27(empty_i)
            algo.reverse_i27(empty_i)
            if !algo.is_sorted_i27(empty_i) { return Ok(1) }
            if algo.binary_search_i27(empty_i, 7).is_some { return Ok(2) }
            if algo.min_i27(empty_i).is_some or algo.max_i27(empty_i).is_some { return Ok(3) }

            // Integer sort, extremes, binary search, reverse
            var nums = list<i27>.new()
            nums.push(42)
            nums.push(-7)
            nums.push(0)
            nums.push(19)
            nums.push(-7)
            nums.push(100)
            nums.push(-99)
            if algo.min_i27(nums).unwrap_or(0) != -99 { return Ok(4) }
            if algo.max_i27(nums).unwrap_or(0) != 100 { return Ok(5) }
            if algo.is_sorted_i27(nums) { return Ok(6) }
            algo.sort_i27(nums)
            if !algo.is_sorted_i27(nums) { return Ok(7) }
            if nums[0] != -99 or nums[1] != -7 or nums[2] != -7 or nums[6] != 100 { return Ok(8) }
            if algo.binary_search_i27(nums, -99).unwrap_or(-1) != 0 { return Ok(9) }
            if algo.binary_search_i27(nums, 42).unwrap_or(-1) != 5 { return Ok(10) }
            if algo.binary_search_i27(nums, 100).unwrap_or(-1) != 6 { return Ok(11) }
            if algo.binary_search_i27(nums, 8).is_some { return Ok(12) }

            algo.reverse_i27(nums)
            if nums[0] != 100 or nums[6] != -99 { return Ok(13) }

            // Float sort with NaN pushed to the end safely
            var floats = list<f54>.new()
            floats.push(2.5)
            floats.push(0.0 / 0.0)
            floats.push(-3.25)
            floats.push(0.0)
            floats.push(-10.0)
            algo.sort_f54(floats)
            if floats[0] != -10.0 or floats[1] != -3.25 or floats[2] != 0.0 or floats[3] != 2.5 {
                return Ok(14)
            }
            if !math.is_nan_f54(floats[4]) { return Ok(15) }

            // String compare, sort, binary search, reverse
            if algo.cmp_string("abc", "abd") != -1 { return Ok(16) }
            if algo.cmp_string("abc", "abc") != 0 { return Ok(17) }
            if algo.cmp_string("abcd", "abc") != 1 { return Ok(18) }

            var words = list<string>.new()
            words.push("pear")
            words.push("apple")
            words.push("orange")
            words.push("banana")
            algo.sort_strings(words)
            if !algo.is_sorted_strings(words) { return Ok(19) }
            if words[0] != "apple" or words[1] != "banana" or words[2] != "orange" or words[3] != "pear" {
                return Ok(20)
            }
            if algo.binary_search_string(words, "orange").unwrap_or(-1) != 2 { return Ok(21) }
            if algo.binary_search_string(words, "plum").is_some { return Ok(22) }
            algo.reverse_strings(words)
            if words[0] != "pear" or words[3] != "apple" { return Ok(23) }

            println("algo-ok")
            return Ok(0)
        }
    "#;
    let (code, stdout, stderr) = run_ok(src);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    assert_eq!(stdout, b"algo-ok\n");
}

#[test]
fn tric_emit_tasm_includes_source_comments_and_runs_identically() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("btvm-tril-tasm-cmt-{}-{stamp}", std::process::id()));
    let pkg_dir = root.join("pkg");
    fs::create_dir_all(&pkg_dir).unwrap();

    let main_path = root.join("main.tril");
    let helper_path = pkg_dir.join("helper.tril");
    let tasm_path = root.join("out.tasm");
    let tef_path = root.join("out.tef");

    fs::write(
        &helper_path,
        "pub func add_mul(a: i27, b: i27) -> i27 {\n    val s = a + b\n    return s * 2\n}\n",
    )
    .unwrap();
    fs::write(
        &main_path,
        "use std.io.println\nuse pkg.helper\nfunc main() -> i27 {\n    val v = helper.add_mul(4, 5)\n    println(\"res=${v}\")\n    return 0\n}\n",
    )
    .unwrap();

    let out_tasm_cmd = std::process::Command::new(env!("CARGO_BIN_EXE_tric"))
        .args([
            OsString::from("build"),
            main_path.as_os_str().to_os_string(),
            OsString::from("--emit=tasm"),
            OsString::from("-o"),
            tasm_path.as_os_str().to_os_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        out_tasm_cmd.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out_tasm_cmd.stderr)
    );

    let out_tef_cmd = std::process::Command::new(env!("CARGO_BIN_EXE_tric"))
        .args([
            OsString::from("build"),
            main_path.as_os_str().to_os_string(),
            OsString::from("-o"),
            tef_path.as_os_str().to_os_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        out_tef_cmd.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out_tef_cmd.stderr)
    );

    let tasm_text = fs::read_to_string(&tasm_path).unwrap();
    let direct_tef_bytes = fs::read(&tef_path).unwrap();
    let _ = fs::remove_dir_all(&root);

    assert!(tasm_text.contains("main.tril:"), "{tasm_text}");
    assert!(tasm_text.contains("helper.tril:"), "{tasm_text}");
    assert!(tasm_text.contains("    ; line "), "{tasm_text}");

    let assembled_bytes = tasm::assemble_to_bytes(&tasm_text).unwrap();
    assert_eq!(assembled_bytes, direct_tef_bytes);

    let assembled_tef = btvm::tef::TefProgram::from_bytes(&assembled_bytes).unwrap();
    let mut vm = Vm::load_with_host(&assembled_tef, Box::new(MemoryHost::new())).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(0));
}
