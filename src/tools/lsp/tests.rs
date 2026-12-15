use super::*;

#[test]
fn test_encode_decode_lsp_framing() {
    let msg = json!({ "jsonrpc": "2.0", "id": 1, "method": "test" });
    let bytes = encode_lsp_message(&msg).expect("encode");

    let mut buf = Vec::new();
    // Feed partial bytes
    buf.extend_from_slice(&bytes[..10]);
    assert_eq!(decode_lsp_message(&mut buf).unwrap(), None);

    // Feed remaining bytes
    buf.extend_from_slice(&bytes[10..]);
    let decoded = decode_lsp_message(&mut buf).unwrap().expect("decode");
    assert_eq!(decoded["id"], 1);
    assert_eq!(decoded["method"], "test");
    assert!(buf.is_empty());
}

#[test]
fn test_multiple_messages_in_one_buffer() {
    let msg1 = json!({ "id": 1, "result": "one" });
    let msg2 = json!({ "id": 2, "result": "two" });

    let mut buf = encode_lsp_message(&msg1).unwrap();
    buf.extend(encode_lsp_message(&msg2).unwrap());

    let d1 = decode_lsp_message(&mut buf)
        .unwrap()
        .expect("first message");
    assert_eq!(d1["id"], 1);
    assert_eq!(d1["result"], "one");

    let d2 = decode_lsp_message(&mut buf)
        .unwrap()
        .expect("second message");
    assert_eq!(d2["id"], 2);
    assert_eq!(d2["result"], "two");
    assert!(buf.is_empty());
}

#[test]
fn test_uri_path_roundtrip_with_spaces() {
    let path = PathBuf::from("/Users/test user/my project/file.rs");
    let uri = path_to_uri(&path);
    assert!(uri.contains("%20"));
    let roundtrip = uri_to_path(&uri).expect("roundtrip");
    assert_eq!(roundtrip, path);
}

#[test]
fn test_normalize_path_and_uri() {
    let p = Path::new("/tmp/test/./sub/../file.rs");
    let norm = normalize_path(p);
    assert!(!norm.to_string_lossy().contains("/./"));
    assert!(!norm.to_string_lossy().contains("/../"));

    let uri = "file:///tmp/test/./sub/../file.rs";
    let norm_u = normalize_uri(uri);
    assert!(!norm_u.contains("/./"));
    assert!(!norm_u.contains("/../"));
}

#[test]
fn test_resolve_line_and_col_by_symbol() {
    let content = "fn main() {\n    let my_var = 42;\n    println!(\"{}\", my_var);\n}\n";
    // Line 2 has 'my_var' starting at column 9 (4 spaces + 'let ')
    let (lsp_line, lsp_char) = resolve_line_and_col(content, 2, None, "my_var");
    assert_eq!(lsp_line, 1);
    assert_eq!(lsp_char, 8); // 0-based character index

    // Search across entire file without line
    let (found_line, found_char) = resolve_line_and_col(content, 0, None, "println");
    assert_eq!(found_line, 2);
    assert_eq!(found_char, 4);
}

#[test]
fn test_format_location_preview() {
    let temp_dir = std::env::temp_dir().join(format!("spavn_test_loc_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();
    let file_path = temp_dir.join("sample.rs");
    fs::write(
        &file_path,
        "line one\npub fn calculate_total() -> u64 {\n    0\n}",
    )
    .unwrap();

    let uri = path_to_uri(&file_path);
    let loc_str = format_location(&uri, 1, 7, &temp_dir);
    assert!(loc_str.contains("sample.rs:2:8: pub fn calculate_total()"));

    let _ = fs::remove_dir_all(&temp_dir);
}
#[test]
fn test_format_diagnostics() {
    let uri = "file:///tmp/test/src/lib.rs";
    let workspace = Path::new("/tmp/test");
    let diags = vec![
        json!({
            "range": { "start": { "line": 4, "character": 10 } },
            "severity": 1,
            "message": "mismatched types"
        }),
        json!({
            "range": { "start": { "line": 9, "character": 2 } },
            "severity": 2,
            "message": "unused variable"
        }),
    ];
    let out = format_diagnostics(&diags, uri, workspace);
    assert!(out.contains("src/lib.rs:5:11 [error] mismatched types"));
    assert!(out.contains("src/lib.rs:10:3 [warning] unused variable"));

    let empty = format_diagnostics(&[], uri, workspace);
    assert_eq!(empty, "(No diagnostics reported for src/lib.rs)");
}

#[test]
#[ignore]
fn test_rust_analyzer_integration() {
    let temp_dir = std::env::temp_dir().join(format!("spavn_lsp_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(temp_dir.join("src")).unwrap();

    let cargo_toml = r#"[package]
name = "test_lsp_proj"
version = "0.1.0"
edition = "2021"
"#;
    let lib_rs = r#"pub fn greet_user(name: &str) -> String {
format!("Hello, {}!", name)
}
"#;
    let main_rs = r#"use test_lsp_proj::greet_user;

fn main() {
let msg = greet_user("world");
println!("{}", msg);
let bad_type: u32 = "type_error_test";
}
"#;
    fs::write(temp_dir.join("Cargo.toml"), cargo_toml).unwrap();
    fs::write(temp_dir.join("src").join("lib.rs"), lib_rs).unwrap();
    fs::write(temp_dir.join("src").join("main.rs"), main_rs).unwrap();

    let bin = resolve_binary("rust-analyzer");
    if bin.is_none() {
        let _ = fs::remove_dir_all(&temp_dir);
        return;
    }
    let ra_bin = bin.unwrap();

    let client =
        LspClient::spawn(&ra_bin, &[], &temp_dir).expect("LspClient::spawn rust-analyzer failed");

    let main_path = temp_dir.join("src").join("main.rs");
    let main_uri = path_to_uri(&main_path);
    client.ensure_document_open(&main_uri, &main_path).unwrap();

    let (lsp_line, lsp_char) = resolve_line_and_col(main_rs, 4, None, "greet_user");
    let start = Instant::now();
    let mut locs = Vec::new();
    while locs.is_empty() && start.elapsed() < Duration::from_secs(30) {
        if let Ok(def_res) = client.send_request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": main_uri },
                "position": { "line": lsp_line, "character": lsp_char }
            }),
            Duration::from_secs(10),
        ) {
            locs = parse_locations(&def_res);
            if !locs.is_empty() {
                break;
            }
        }
        thread::sleep(Duration::from_millis(500));
    }

    assert!(!locs.is_empty(), "Should find definition for greet_user");
    let formatted = format_location_results(&locs, &temp_dir, 100);
    assert!(
        formatted.contains("lib.rs"),
        "Definition should be in lib.rs"
    );

    // 2. Diagnostics: assert deliberate type error is reported
    let diags = wait_for_diagnostics(&client, &main_uri, Duration::from_secs(25));
    let diag_str = format_diagnostics(&diags, &main_uri, &temp_dir);
    println!("Temp project diagnostics:\n{}", diag_str);
    assert!(
        diag_str.contains("mismatched types") || diag_str.contains("expected `u32`"),
        "Diagnostics should contain type mismatch error, got: {}",
        diag_str
    );
    assert!(
        diag_str.contains("main.rs:6"),
        "Diagnostics should point to main.rs line 6, got: {}",
        diag_str
    );
    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
#[ignore]
fn test_spavn_repo_integration() {
    let repo_root = detect_workspace_root(Path::new("src/turn/mod.rs"));
    let mut ctx = ToolContext::new(
        AccessMode::Sovereign,
        "local".to_string(),
        repo_root,
        crate::spavn_engine::AgentPhase::Code,
    );

    // 1. Definition of evaluate_loop_guard in src/turn.rs (locate line dynamically so edits to turn.rs do not drift the test)
    let turn_src = fs::read_to_string("src/turn/mod.rs").expect("read src/turn.rs");
    let eval_line = turn_src
        .lines()
        .position(|l| l.contains("evaluate_loop_guard("))
        .map(|i| i + 1)
        .expect("evaluate_loop_guard call present in src/turn.rs");
    let def_res = exec_lsp(
        &mut ctx,
        &json!({
            "op": "definition",
            "path": "src/turn/mod.rs",
            "line": eval_line,
            "symbol": "evaluate_loop_guard"
        }),
    );
    println!("Definition result:\n{}", def_res);
    assert!(
        def_res.contains("src/harness.rs"),
        "evaluate_loop_guard should resolve to src/harness.rs, got: {}",
        def_res
    );

    // 2. Diagnostics for src/harness.rs
    let diag_res = exec_lsp(
        &mut ctx,
        &json!({
            "op": "diagnostics",
            "path": "src/harness.rs",
            "timeout_sec": 10
        }),
    );
    println!("Diagnostics result:\n{}", diag_res);
    assert!(!diag_res.is_empty());
    assert!(
        !diag_res.contains("/./"),
        "Diagnostics result should not contain /./, got: {}",
        diag_res
    );
    assert!(
        diag_res.contains("src/harness.rs"),
        "Diagnostics result should contain relative path src/harness.rs, got: {}",
        diag_res
    );
}

#[test]
fn format_warm_diagnostics_filters_errors_and_warnings() {
    let diags = vec![
        json!({
            "severity": 1,
            "range": { "start": { "line": 9, "character": 4 } },
            "message": "mismatched types: expected u32, found &str"
        }),
        json!({
            "severity": 3,
            "range": { "start": { "line": 1, "character": 0 } },
            "message": "info hint should be ignored"
        }),
    ];
    let out = format_warm_diagnostics(&diags, "src/lib.rs");
    assert!(out.contains("[LSP DIAGNOSTICS for src/lib.rs]:"));
    assert!(out.contains("L10:5: [error] mismatched types"));
    assert!(!out.contains("info hint"));
    // Cold path returns empty immediately without spawning a server.
    assert!(quick_warm_diagnostics(Path::new("/nonexistent/file.rs")).is_empty());
    assert!(server_bin_matches_spec(
        "/opt/homebrew/bin/rust-analyzer",
        "rust-analyzer"
    ));
    assert!(!server_bin_matches_spec(
        "/opt/homebrew/bin/rust-analyzer",
        "typescript-language-server"
    ));
}

#[test]
fn lsp_text_edits_apply_in_reverse_order_with_utf16_columns() {
    let dir = std::env::temp_dir().join(format!("spavn-lsp-edit-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.ts");
    fs::write(&file, "const x = 1;\nconst y = 2;\n").unwrap();
    let edits = vec![
        json!({
            "range": {
                "start": {"line": 0, "character": 6},
                "end": {"line": 0, "character": 7}
            },
            "newText": "value"
        }),
        json!({
            "range": {
                "start": {"line": 1, "character": 6},
                "end": {"line": 1, "character": 7}
            },
            "newText": "other"
        }),
    ];
    let n = apply_text_edits_to_path(&file, &edits).unwrap();
    assert_eq!(n, 2);
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "const value = 1;\nconst other = 2;\n"
    );
    // Emoji before edit point: LSP character offsets are UTF-16 code units.
    fs::write(&file, "// 😀\nconst x = 1;\n").unwrap();
    let offset = lsp_byte_offset("// 😀\nconst x = 1;\n", 1, 6);
    assert_eq!(&"// 😀\nconst x = 1;\n"[offset..offset + 1], "x");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn workspace_edit_is_confined_to_project_root() {
    let base = std::env::temp_dir().join(format!(
        "spavn-lsp-root-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let root = base.join("root");
    let outside = base.join("outside.txt");
    fs::create_dir_all(&root).unwrap();
    fs::write(&outside, "secret\n").unwrap();
    let outside_uri = format!("file://{}", outside.display());
    let edit = json!({
        "changes": {
            outside_uri: [{
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
                "newText": "hacked"
            }]
        }
    });
    let err = apply_workspace_edit(&edit, &root).unwrap_err();
    assert!(err.contains("outside project root"), "{err}");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "secret\n");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn workspace_edit_handles_resource_operations() {
    let root = std::env::temp_dir().join(format!(
        "spavn-lsp-res-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let created = root.join("new.py");
    let renamed = root.join("renamed.py");
    let edit = json!({
        "documentChanges": [
            {"kind": "create", "uri": format!("file://{}", created.display())},
            {"kind": "rename", "oldUri": format!("file://{}", created.display()), "newUri": format!("file://{}", renamed.display())}
        ]
    });
    let msg = apply_workspace_edit(&edit, &root).unwrap();
    assert!(msg.contains("created"), "{msg}");
    assert!(msg.contains("renamed"), "{msg}");
    assert!(renamed.exists());
    assert!(!created.exists());
    let delete = json!({
        "documentChanges": [{"kind": "delete", "uri": format!("file://{}", renamed.display())}]
    });
    apply_workspace_edit(&delete, &root).unwrap();
    assert!(!renamed.exists());
    let _ = fs::remove_dir_all(&root);
}
