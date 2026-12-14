use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::index::ProjectIndex;
use crate::server::LspServer;
use crate::transport::{read_message, write_message};
use crate::uri::{LineIndex, LspPosition, normalize_path, path_to_uri, uri_to_path};
use crate::workspace::analyze_document;

struct TempDirGuard {
    dir: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn uri_roundtrip_and_utf16_line_index() {
    let tmp = TempDirGuard::new("tril_lsp_uri");
    let file = tmp.dir.join("hello world.tril");
    fs::write(&file, "").unwrap();

    let uri = path_to_uri(&file);
    assert!(uri.starts_with("file:///"));
    let decoded = uri_to_path(&uri).expect("uri_to_path should decode");
    assert_eq!(normalize_path(&decoded), normalize_path(&file));

    // Line 0: ascii, Line 1: 4-byte emoji (UTF-16 len = 2) + ASCII
    let src = "val a = 1\r\nval s = \"🚀x\"\n";
    let idx = LineIndex::new(src);
    let x_byte = src.find('x').unwrap();
    let pos = idx.offset_to_position(src, x_byte);
    // `val s = "` (9) + `🚀` (2 UTF-16 code units) = 11
    assert_eq!(
        pos,
        LspPosition {
            line: 1,
            character: 11
        }
    );
    assert_eq!(idx.position_to_offset(src, pos), x_byte);
}

#[test]
fn multifile_project_overlay_diagnostics_and_intelligence() {
    let tmp = TempDirGuard::new("tril_lsp_proj");
    let src_dir = tmp.dir.join("src");
    fs::create_dir_all(&src_dir).unwrap();

    fs::write(
        tmp.dir.join("trit.toml"),
        "[package]\nname = \"demo_app\"\nversion = \"0.1.0\"\nkind = \"bin\"\n",
    )
    .unwrap();

    let helpers_path = src_dir.join("helpers.tril");
    fs::write(
        &helpers_path,
        "// Adds two balanced integers.\npub func add_pair(a: i27, b: i27) -> i27 {\n    return a + b\n}\n",
    )
    .unwrap();

    let main_path = src_dir.join("main.tril");
    let valid_main = "\
use std.io
use helpers

func main() -> i27 {
    val total = helpers.add_pair(10, 32)
    return total
}
";
    fs::write(&main_path, valid_main).unwrap();

    let mut open = HashMap::new();
    let norm_main = normalize_path(&main_path);
    let norm_helpers = normalize_path(&helpers_path);

    // 1. Type error in unsaved overlay buffer triggers targeted diagnostic.
    open.insert(
        norm_main.clone(),
        "use helpers\nfunc main() -> i27 {\n    val bad: i27 = true\n    return bad\n}\n"
            .to_string(),
    );
    let snap_err = analyze_document(
        &main_path,
        &Arc::new(open.clone()),
        std::slice::from_ref(&tmp.dir),
    );
    let main_uri = path_to_uri(&norm_main);
    let err_diags = snap_err
        .diagnostics
        .get(&main_uri)
        .expect("expected error diagnostics");
    assert!(!err_diags.is_empty());

    // 2. Fix overlay buffer -> zero diagnostics + full semantic features.
    open.insert(norm_main.clone(), valid_main.to_string());
    let snap = analyze_document(&main_path, &Arc::new(open), std::slice::from_ref(&tmp.dir));
    assert!(
        snap.diagnostics.values().all(Vec::is_empty),
        "unexpected diagnostics after fix: {:?}",
        snap.diagnostics
    );

    let index = ProjectIndex::build(&snap);

    // Document symbols
    let doc_syms = index.document_symbols(&main_path);
    assert!(doc_syms.iter().any(|s| s["name"] == "main"));

    // Hover on `helpers.add_pair` -> signature + doc comment
    let call_line = 4u32;
    let call_col = valid_main
        .lines()
        .nth(call_line as usize)
        .unwrap()
        .find("add_pair")
        .unwrap() as u32;
    let hover = index
        .hover(
            &main_path,
            LspPosition {
                line: call_line,
                character: call_col + 2,
            },
        )
        .expect("hover on add_pair");
    let md = hover["contents"]["value"].as_str().unwrap();
    assert!(md.contains("add_pair"));
    assert!(md.contains("Adds two balanced integers"));

    // Hover on local `total` -> inferred `i27`
    let total_col = valid_main
        .lines()
        .nth(call_line as usize)
        .unwrap()
        .find("total")
        .unwrap() as u32;
    let hover_total = index
        .hover(
            &main_path,
            LspPosition {
                line: call_line,
                character: total_col + 1,
            },
        )
        .expect("hover on local total");
    assert!(
        hover_total["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("i27")
    );

    // Go to definition on `helpers.add_pair` -> `src/helpers.tril`
    let def = index
        .goto_definition(
            &main_path,
            LspPosition {
                line: call_line,
                character: call_col + 2,
            },
        )
        .expect("definition for add_pair");
    assert_eq!(def["uri"].as_str().unwrap(), path_to_uri(&norm_helpers));
    assert_eq!(def["range"]["start"]["line"].as_u64().unwrap(), 1);

    // References across modules for `add_pair`
    let refs = index.find_references(
        &main_path,
        LspPosition {
            line: call_line,
            character: call_col + 2,
        },
        true,
    );
    assert!(refs.len() >= 2);

    // Completion on `use std.`
    let mut open2 = HashMap::new();
    let comp_src = "use std.\nfunc main() -> i27 { return 0 }\n";
    open2.insert(norm_main.clone(), comp_src.to_string());
    let snap2 = analyze_document(&main_path, &Arc::new(open2), std::slice::from_ref(&tmp.dir));
    let idx2 = ProjectIndex::build(&snap2);
    let std_comps = idx2.completions(
        &main_path,
        LspPosition {
            line: 0,
            character: 8,
        },
    );
    assert!(std_comps.iter().any(|c| c["label"] == "io"));
    assert!(std_comps.iter().any(|c| c["label"] == "json"));
    assert!(std_comps.iter().any(|c| c["label"] == "net"));
    assert!(std_comps.iter().any(|c| c["label"] == "http"));

    // Member completion on `helpers.`
    let mut open3 = HashMap::new();
    let mem_src = "use helpers\nfunc main() -> i27 {\n    return helpers.\n}\n";
    open3.insert(norm_main, mem_src.to_string());
    let snap3 = analyze_document(&main_path, &Arc::new(open3), std::slice::from_ref(&tmp.dir));
    let idx3 = ProjectIndex::build(&snap3);
    let mem_comps = idx3.completions(
        &main_path,
        LspPosition {
            line: 2,
            character: 19,
        },
    );
    assert!(mem_comps.iter().any(|c| c["label"] == "add_pair"));

    // Signature help inside `add_pair(10, `
    let mut open4 = HashMap::new();
    let sig_src = "use helpers\nfunc main() -> i27 {\n    return helpers.add_pair(10, \n}\n";
    open4.insert(normalize_path(&main_path), sig_src.to_string());
    let snap4 = analyze_document(&main_path, &Arc::new(open4), std::slice::from_ref(&tmp.dir));
    let idx4 = ProjectIndex::build(&snap4);
    let sig = idx4
        .signature_help(
            &main_path,
            LspPosition {
                line: 2,
                character: 32,
            },
        )
        .expect("signature help for add_pair");
    assert_eq!(sig["activeParameter"].as_u64().unwrap(), 1);

    // Semantic tokens
    let sem = index.semantic_tokens(&main_path);
    assert!(!sem.is_empty());
    assert_eq!(sem.len() % 5, 0);
}

#[test]
fn stdio_json_rpc_roundtrip() {
    let tmp = TempDirGuard::new("tril_lsp_rpc");
    let main_path = tmp.dir.join("solo.tril");
    fs::write(&main_path, "func main() -> i27 { return 0 }\n").unwrap();
    let root_uri = path_to_uri(&tmp.dir);
    let doc_uri = path_to_uri(&main_path);

    let mut input_bytes = Vec::new();
    let msgs = vec![
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "rootUri": root_uri }
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": {}
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": doc_uri,
                    "languageId": "tril",
                    "version": 1,
                    "text": "func main() -> i27 {\n    val x: i27 = true\n    return x\n}\n"
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": doc_uri, "version": 2 },
                "contentChanges": [{
                    "text": "/// Computes forty-two.\nfunc answer() -> i27 { return 42 }\nfunc main() -> i27 {\n    return answer()\n}\n"
                }]
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": doc_uri },
                "position": { "line": 3, "character": 12 }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/documentSymbol",
            "params": {
                "textDocument": { "uri": doc_uri }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "shutdown",
            "params": null
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "exit",
            "params": null
        }),
    ];
    for m in msgs {
        write_message(&mut input_bytes, &m).unwrap();
    }

    let mut reader = Cursor::new(input_bytes);
    let mut output_bytes = Vec::new();
    let mut server = LspServer::new();
    server.serve(&mut reader, &mut output_bytes).unwrap();

    let mut out_reader = Cursor::new(output_bytes);
    let mut responses = Vec::new();
    while let Some(msg) = read_message(&mut out_reader).unwrap() {
        responses.push(msg);
    }

    let find_id = |id: u64| -> Value {
        responses
            .iter()
            .find(|m| m.get("id").and_then(Value::as_u64) == Some(id))
            .cloned()
            .unwrap()
    };

    let init_resp = find_id(1);
    assert!(
        init_resp["result"]["capabilities"]["hoverProvider"]
            .as_bool()
            .unwrap()
    );
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "tril-lsp");

    let hover_resp = find_id(2);
    let hover_text = hover_resp["result"]["contents"]["value"].as_str().unwrap();
    assert!(hover_text.contains("answer() -> i27"));
    assert!(hover_text.contains("Computes forty-two"));

    let sym_resp = find_id(3);
    assert_eq!(sym_resp["result"].as_array().unwrap().len(), 2);

    // Last diagnostics notification cleared errors after didChange fix.
    let diags: Vec<&Value> = responses
        .iter()
        .filter(|m| {
            m.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
        })
        .collect();
    assert!(diags.len() >= 2);
    assert!(
        !diags[0]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        diags.last().unwrap()["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

fn assert_doc_symbols_valid(syms: &[Value]) {
    let to_pos = |v: &Value| -> (u64, u64) {
        (
            v["line"].as_u64().unwrap(),
            v["character"].as_u64().unwrap(),
        )
    };
    for sym in syms {
        let r_start = to_pos(&sym["range"]["start"]);
        let r_end = to_pos(&sym["range"]["end"]);
        let s_start = to_pos(&sym["selectionRange"]["start"]);
        let s_end = to_pos(&sym["selectionRange"]["end"]);
        assert!(
            r_start <= s_start && s_start <= s_end && s_end <= r_end,
            "selectionRange must be contained in range for symbol '{}': range={r_start:?}..{r_end:?}, sel={s_start:?}..{s_end:?}",
            sym["name"]
        );
        if let Some(children) = sym["children"].as_array() {
            assert_doc_symbols_valid(children);
        }
    }
}

#[test]
fn document_symbols_always_preserve_selection_range_containment() {
    let tmp = TempDirGuard::new("tril_lsp_sym_bounds");
    let rich_path = tmp.dir.join("rich.tril");
    let rich_src = "\
pub interface Greet {
    func greet(self) -> str
}

pub struct Person: Greet {
    pub var name: str
    func create(name: str) -> Person {
        return Person { name: name }
    }
}

extend Person: Greet {
    func greet(self) -> str {
        return self.name
    }
}

pub enum State {
    Idle,
    Running(speed: i27)
}

pub type Count = i27
pub val LIMIT: i27 = 100

func main() -> i27 {
    return 0
}
";
    fs::write(&rich_path, rich_src).unwrap();
    let mut open = HashMap::new();
    let norm = normalize_path(&rich_path);
    open.insert(norm.clone(), rich_src.to_string());

    let snap = analyze_document(
        &rich_path,
        &Arc::new(open.clone()),
        std::slice::from_ref(&tmp.dir),
    );
    let syms = ProjectIndex::build(&snap).document_symbols(&rich_path);
    assert!(syms.len() >= 6);
    assert_doc_symbols_valid(&syms);

    // Also test broken mid-typing source hitting token recovery (`recover_from_tokens`).
    let broken_src = "use std.io\npub func broken(x: i27) -> i27 {\n    val y = x.\n}\n";
    open.insert(norm, broken_src.to_string());
    let snap_broken = analyze_document(&rich_path, &Arc::new(open), std::slice::from_ref(&tmp.dir));
    let broken_syms = ProjectIndex::build(&snap_broken).document_symbols(&rich_path);
    assert!(!broken_syms.is_empty());
    assert_doc_symbols_valid(&broken_syms);
}

#[test]
fn lsp_document_formatting_returns_full_edit_and_skips_clean_or_broken() {
    let tmp = TempDirGuard::new("tril_lsp_fmt");
    let main_path = tmp.dir.join("main.tril");
    let messy = "func  main( )  -> i27 {\nval x=1+2\nreturn x\n}\n";
    fs::write(&main_path, messy).unwrap();
    let uri = path_to_uri(&main_path);

    let mut input = Vec::new();
    write_message(
        &mut input,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "rootUri": path_to_uri(&tmp.dir) }
        }),
    )
    .unwrap();
    write_message(
        &mut input,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": { "uri": uri, "languageId": "tril", "version": 1, "text": messy }
            }
        }),
    )
    .unwrap();
    write_message(
        &mut input,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/formatting",
            "params": {
                "textDocument": { "uri": uri },
                "options": { "tabSize": 4, "insertSpaces": true }
            }
        }),
    )
    .unwrap();
    let formatted_expected = tril::fmt::format_source(messy).unwrap();
    write_message(
        &mut input,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [{ "text": formatted_expected }]
            }
        }),
    )
    .unwrap();
    write_message(
        &mut input,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/formatting",
            "params": {
                "textDocument": { "uri": uri },
                "options": { "tabSize": 4, "insertSpaces": true }
            }
        }),
    )
    .unwrap();
    write_message(
        &mut input,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri, "version": 3 },
                "contentChanges": [{ "text": "func broken( {" }]
            }
        }),
    )
    .unwrap();
    write_message(
        &mut input,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "textDocument/formatting",
            "params": {
                "textDocument": { "uri": uri },
                "options": { "tabSize": 4, "insertSpaces": true }
            }
        }),
    )
    .unwrap();
    write_message(
        &mut input,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "shutdown", "params": null }),
    )
    .unwrap();
    write_message(&mut input, &json!({ "jsonrpc": "2.0", "method": "exit" })).unwrap();

    let mut reader = Cursor::new(input);
    let mut output = Vec::new();
    let mut server = LspServer::new();
    server.serve(&mut reader, &mut output).unwrap();

    let mut out_cur = Cursor::new(output);
    let mut responses = Vec::new();
    while let Some(msg) = read_message(&mut out_cur).unwrap() {
        responses.push(msg);
    }
    let by_id = |id: i64| -> &Value {
        responses
            .iter()
            .find(|m| m.get("id").and_then(Value::as_i64) == Some(id))
            .unwrap()
    };

    assert_eq!(
        by_id(1)["result"]["capabilities"]["documentFormattingProvider"],
        true
    );
    let edits_messy = by_id(2)["result"].as_array().unwrap();
    assert_eq!(edits_messy.len(), 1);
    assert_eq!(
        edits_messy[0]["newText"].as_str().unwrap(),
        formatted_expected
    );
    assert!(by_id(3)["result"].as_array().unwrap().is_empty());
    assert!(by_id(4)["result"].as_array().unwrap().is_empty());
}
