use super::*;

#[test]
fn ansi_colored_compiler_diag_extracts_file_and_line() {
    let colored = "\x1b[1m\x1b[38;5;9merror[E0308]\x1b[0m: mismatched types\n  \x1b[38;5;12m-->\x1b[0m src/turn.rs:248:12";
    assert!(has_compiler_or_test_error_signature(colored));
    let mut cands = Vec::new();
    for l in colored.lines() {
        cands.extend(parse_diag_file_line_candidates(l));
    }
    assert_eq!(cands, vec![("src/turn.rs".to_string(), 248)]);
}

#[test]
fn word_boundary_and_arity_detection_work_for_impact_radar() {
    assert!(contains_word_boundary_ident(
        "    let x = compute_total(&items);",
        "compute_total"
    ));
    assert!(!contains_word_boundary_ident(
        "    let x = compute_total_v2(&items);",
        "compute_total"
    ));
    assert!(!contains_word_boundary_ident(
        "    // compute_total(&items);",
        "compute_total"
    ));
    assert_eq!(
        extract_function_arity(
            "pub fn compute_total(&self, a: i32, b: bool) -> i32 {",
            "compute_total"
        ),
        Some(2)
    );
    assert_eq!(
        extract_function_arity(
            "pub fn compute_total(&self, a: i32, b: bool, c: &str) -> i32 {",
            "compute_total"
        ),
        Some(3)
    );
}

#[test]
fn fuzzy_self_heal_handles_intra_line_whitespace_and_minor_drift() {
    let src = "fn compute_total(items: &[i32]) -> i32 {\n    let mut sum = 0;\n    for item in items {\n        sum += *item;\n    }\n    sum\n}\n";
    // Layer A: extra internal whitespace (`let  mut   sum = 0;`)
    let mut delta = 0isize;
    let (updated_a, label_a, _, _) = apply_edit_hunk_in_memory(
        src,
        "src/lib.rs",
        "    let  mut   sum = 0;\n    for item in items {",
        "    let mut sum: i32 = 0;\n    for item in items {",
        None,
        None,
        &mut delta,
    )
    .expect("Layer A intra-line whitespace collapse should succeed");
    assert!(label_a.contains("intra-line whitespace-healed"));
    assert!(updated_a.contains("let mut sum: i32 = 0;"));

    // Layer B: 5-line block where 1 middle line has minor drift (`sum += item;` vs `sum += *item;`)
    let mut delta_b = 0isize;
    let (updated_b, label_b, _, _) = apply_edit_hunk_in_memory(
        src,
        "src/lib.rs",
        "    let mut sum = 0;\n    for item in items {\n        sum += item;\n    }\n    sum",
        "    items.iter().sum()",
        None,
        None,
        &mut delta_b,
    )
    .expect("Layer B anchor-locked fuzzy self-heal should succeed");
    assert!(label_b.contains("fuzzy self-healed match"));
    assert!(updated_b.contains("items.iter().sum()"));
}

#[test]
fn stale_external_modification_rejects_text_edit() {
    let unique_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp_dir = std::env::temp_dir().join(format!("spavn_test_stale_{}", unique_id));
    let _ = fs::create_dir_all(&temp_dir);
    let test_file = temp_dir.join("code.rs");
    fs::write(&test_file, "fn main() {\n    println!(\"hello\");\n}\n").unwrap();

    let mut c = ToolContext::new(
        AccessMode::Sovereign,
        "local".to_string(),
        temp_dir.clone(),
        crate::spavn_engine::AgentPhase::Code,
    );
    let file_path = test_file.to_string_lossy().to_string();

    // 1. Spavn reads/records the initial file version
    c.record_file_mtime(&file_path);
    assert!(!c.is_external_stale_version(&file_path));

    // 2. External modification happens on disk
    std::thread::sleep(std::time::Duration::from_millis(10));
    fs::write(
        &test_file,
        "fn main() {\n    println!(\"externally modified\");\n}\n",
    )
    .unwrap();
    assert!(c.is_external_stale_version(&file_path));

    // 3. Spavn edit with non-empty old_text must be rejected with FS_STALE_VERSION
    let edit_args = serde_json::json!({
        "path": &file_path,
        "old_text": "    println!(\"hello\");",
        "new_text": "    println!(\"spavn edit\");"
    });
    let result = exec_edit(&mut c, &edit_args);
    assert!(
        result.contains("Edit error [FS_STALE_VERSION]"),
        "Expected FS_STALE_VERSION error, got: {}",
        result
    );
    assert!(
        result.contains("changed on disk since your last read; re-read the region and retry"),
        "Expected exact prompt error message, got: {}",
        result
    );

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn consecutive_spavn_edits_to_same_file_succeed() {
    let unique_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp_dir = std::env::temp_dir().join(format!("spavn_test_consec_{}", unique_id));
    let _ = fs::create_dir_all(&temp_dir);
    let test_file = temp_dir.join("main.rs");
    fs::write(&test_file, "fn a() {}\nfn b() {}\n").unwrap();

    let mut c = ToolContext::new(
        AccessMode::Sovereign,
        "local".to_string(),
        temp_dir.clone(),
        crate::spavn_engine::AgentPhase::Code,
    );
    let file_path = test_file.to_string_lossy().to_string();
    c.record_file_mtime(&file_path);

    // Edit 1: change fn a
    let args1 = serde_json::json!({
        "path": &file_path,
        "old_text": "fn a() {}",
        "new_text": "fn a() { println!(\"1\"); }"
    });
    let res1 = exec_edit(&mut c, &args1);
    assert!(
        res1.starts_with("Successfully edited"),
        "res1 failed: {}",
        res1
    );
    assert!(!c.is_external_stale_version(&file_path));

    // Edit 2: consecutive edit to fn b should NOT be blocked as stale
    let args2 = serde_json::json!({
        "path": &file_path,
        "old_text": "fn b() {}",
        "new_text": "fn b() { println!(\"2\"); }"
    });
    let res2 = exec_edit(&mut c, &args2);
    assert!(
        res2.starts_with("Successfully edited"),
        "res2 failed: {}",
        res2
    );

    let content = fs::read_to_string(&test_file).unwrap();
    assert!(content.contains("fn a() { println!(\"1\"); }"));
    assert!(content.contains("fn b() { println!(\"2\"); }"));

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn unseen_file_edit_succeeds() {
    let unique_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp_dir = std::env::temp_dir().join(format!("spavn_test_unseen_{}", unique_id));
    let _ = fs::create_dir_all(&temp_dir);
    let test_file = temp_dir.join("unseen.rs");
    fs::write(
        &test_file,
        "fn greeting() -> &'static str {\n    \"hi\"\n}\n",
    )
    .unwrap();

    let mut c = ToolContext::new(
        AccessMode::Sovereign,
        "local".to_string(),
        temp_dir.clone(),
        crate::spavn_engine::AgentPhase::Code,
    );
    let file_path = test_file.to_string_lossy().to_string();
    // File was never read/recorded in this session
    assert!(!c.is_external_stale_version(&file_path));

    let args = serde_json::json!({
        "path": &file_path,
        "old_text": "    \"hi\"",
        "new_text": "    \"hello world\""
    });
    let res = exec_edit(&mut c, &args);
    assert!(
        res.starts_with("Successfully edited"),
        "Edit should succeed for unseen file: {}",
        res
    );

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn go_work_parser_handles_blocks_single_line_and_comments() {
    let content = r#"
go 1.22.0

// Root workspace comment
use (
./services/auth // auth service
./services/billing
"services/payment"
)

use ./gateway
use "services/notification" // trailing comment
use ( ./single-paren-mod )

replace example.com/auth => ./services/auth
"#;
    let mods = parse_go_work_modules(content);
    assert_eq!(
        mods,
        vec![
            "./services/auth",
            "./services/billing",
            "services/payment",
            "./gateway",
            "services/notification",
            "./single-paren-mod",
        ]
    );
}

#[test]
fn gate_command_construction_for_go_work_root_does_not_run_at_root() {
    let unique_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp_dir = std::env::temp_dir().join(format!("spavn_test_gowork_{}", unique_id));
    let _ = fs::create_dir_all(temp_dir.join("svc1"));
    let _ = fs::create_dir_all(temp_dir.join("svc2"));
    fs::write(
        temp_dir.join("go.work"),
        "go 1.22\n\nuse (\n    ./svc1\n    ./svc2\n)\n",
    )
    .unwrap();

    let gates = crate::spavn_engine::detect_project_gates(&temp_dir.to_string_lossy());
    let go_gates: Vec<&(String, String)> = gates
        .iter()
        .filter(|(name, _)| name.starts_with("go-vet"))
        .collect();
    assert_eq!(go_gates.len(), 2);
    for (_, cmd) in &go_gates {
        assert!(
            !cmd.starts_with("go vet ./..."),
            "Command must not run at workspace root! Got: {}",
            cmd
        );
        assert!(
            cmd.contains("cd ./svc1 && go vet ./...") || cmd.contains("cd ./svc2 && go vet ./..."),
            "Command must change into module dir! Got: {}",
            cmd
        );
    }

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn reindent_replacement_lines_intentional_dedent_and_unindented_rules() {
    // Scenario 1: Model intentionally dedents with exact-indented old_text (should NOT re-indent)
    let src = [
        "        if condition {",
        "            do_work();",
        "        }",
    ];
    let old_exact = "        if condition {\n            do_work();\n        }";
    let new_dedent = "    do_work();"; // Intentionally dedented to 4 spaces
    let res1 = reindent_replacement_lines(&src, old_exact, new_dedent);
    assert_eq!(res1, vec!["    do_work();"]); // NOT re-indented to 8 spaces!

    // Scenario 2: Model intentionally dedents to 0 spaces with exact-indented old_text
    let new_dedent_zero = "do_work();";
    let res2 = reindent_replacement_lines(&src, old_exact, new_dedent_zero);
    assert_eq!(res2, vec!["do_work();"]); // Preserves 0 spaces!

    // Scenario 3: Model supplies unindented old_text & unindented new_text
    // (Model omitted indentation; should re-anchor replacement to src_indent)
    let old_unindented = "if condition {\n    do_work();\n}";
    let new_unindented = "do_work();";
    let res3 = reindent_replacement_lines(&src, old_unindented, new_unindented);
    assert_eq!(res3, vec!["        do_work();"]); // Re-anchored to matched block base indent (8 spaces)
}

#[test]
fn rejects_compacted_placeholder_in_write_and_edit() {
    assert!(is_compacted_placeholder("/* compacted */"));
    assert!(is_compacted_placeholder("  /* compacted */\n"));
    assert!(is_compacted_placeholder(
        "[SPAVN_HISTORY_OMITTED: 4200 bytes already written to disk]"
    ));
    assert!(!is_compacted_placeholder("fn main() {}\n"));

    let mut delta = 0isize;
    let err = apply_edit_hunk_in_memory(
        "fn main() {}\n",
        "src/main.rs",
        "fn main() {}",
        "/* compacted */",
        None,
        None,
        &mut delta,
    )
    .unwrap_err();
    assert!(
        err.contains("COMPACTED_PLACEHOLDER_REJECTED"),
        "got: {}",
        err
    );
}

#[test]
fn repo_map_prioritizes_referenced_core_files() {
    let dir = std::env::temp_dir().join(format!("spavn-repomap-rank-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    // Alphabetically early unrelated files that reference `z_core_engine`.
    fs::write(
        dir.join("src/a_one.rs"),
        "use crate::z_core_engine;
pub fn a_one() {}
",
    )
    .unwrap();
    fs::write(
        dir.join("src/a_two.rs"),
        "use crate::z_core_engine;
pub fn a_two() {}
",
    )
    .unwrap();
    fs::write(
        dir.join("src/a_three.rs"),
        "use crate::z_core_engine;
pub fn a_three() {}
",
    )
    .unwrap();
    fs::write(
        dir.join("src/z_core_engine.rs"),
        "pub fn run_core_engine() {}
",
    )
    .unwrap();

    let map = build_live_project_signatures(dir.to_str().unwrap());
    let pos_core = map.find("z_core_engine.rs").expect("core file present");
    let pos_a = map.find("a_one.rs").expect("caller file present");
    assert!(
        pos_core < pos_a,
        "heavily referenced core file must rank ahead of alphabetical callers:
{map}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn missing_new_text_is_rejected_and_keeps_file() {
    assert_eq!(
        super::new_text_arg(&serde_json::json!({"old_text": "a"})),
        None
    );
    assert_eq!(
        super::new_text_arg(&serde_json::json!({"old_text": "a", "new_text": ""})),
        Some("")
    );
    assert_eq!(
        super::new_text_arg(&serde_json::json!({"new_string": "b"})),
        Some("b")
    );
    assert!(super::missing_new_text_error("x.py").contains("MISSING_NEW_TEXT"));
}

#[test]
fn diag_paths_cover_windows_stack_traces_and_spaces() {
    let parse = |l: &str| parse_diag_file_line_candidates(l);
    let one = |l: &str, want: &str, n: usize| {
        let got = parse(l);
        assert!(got.contains(&(want.to_string(), n)), "{l:?} -> {got:?}");
    };
    one(
        " --> C:\\Users\\u\\proj\\src\\main.rs:248:12",
        "C:\\Users\\u\\proj\\src\\main.rs",
        248,
    );
    one(
        "C:\\proj\\src\\a.c:42:5: error: expected ;",
        "C:\\proj\\src\\a.c",
        42,
    );
    one(
        "thread 'main' panicked at C:\\p\\src\\lib.rs:7:9:",
        "C:\\p\\src\\lib.rs",
        7,
    );
    one(
        "    at run (/home/u/app/index.js:10:5)",
        "/home/u/app/index.js",
        10,
    );
    one(
        "    at run (C:\\app\\index.js:10:5)",
        "C:\\app\\index.js",
        10,
    );
    one("    at file:///C:/app/index.js:10:5", "C:/app/index.js", 10);
    one(
        "  at Object.<anonymous> (src/a.test.ts:12:5)",
        "src/a.test.ts",
        12,
    );
    one("\tat com.x.Main.run(Main.java:42)", "Main.java", 42);
    one("  at (src/(group)/page.tsx:3:4)", "src/(group)/page.tsx", 3);
    one(
        " --> /Users/Tugay Oktay/my project/src/main.rs:248:12",
        "/Users/Tugay Oktay/my project/src/main.rs",
        248,
    );
    one(
        " --> C:\\Users\\Tugay Oktay\\my project\\src\\main.rs:248:12",
        "C:\\Users\\Tugay Oktay\\my project\\src\\main.rs",
        248,
    );
    assert!(parse("see https://github.com/a/b/blob/main/src/x.rs:12").is_empty());
    assert!(parse("error[E0308]: mismatched types").is_empty());
}

#[test]
fn dependency_filter_skips_interpreter_trees_not_project_folders() {
    for lib in [
        "/usr/lib/python3.11/json/__init__.py",
        "/home/u/.venv/lib/python3.12/site-packages/x.py",
        "C:\\Users\\u\\AppData\\Local\\Programs\\Python\\Python311\\Lib\\subprocess.py",
        "C:\\Python311\\Lib\\site-packages\\x.py",
        "/home/u/app/Node_Modules/x.js",
        "/home/u/go/pkg/mod/github.com/a/b@v1/x.go",
    ] {
        assert!(is_dependency_source(std::path::Path::new(lib)), "{lib}");
    }
    for mine in [
        "/home/u/project/lib/python_helpers/x.py",
        "/home/u/p/lib/python_utils/a.py",
        "/home/u/p/python_apps/lib.py",
        "/home/u/p/src/main.rs",
    ] {
        assert!(!is_dependency_source(std::path::Path::new(mine)), "{mine}");
    }
}

#[test]
fn error_context_reads_the_spaced_project_file_and_skips_library_frames() {
    let root = std::env::temp_dir().join(format!("spavn diag {}", std::process::id()));
    let src = root.join("my project/src");
    let lib = root.join(".venv/lib/python3.11/site-packages");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&lib).unwrap();
    let body: String = (1..=12).map(|i| format!("line{i}\n")).collect();
    std::fs::write(src.join("main.rs"), &body).unwrap();
    std::fs::write(lib.join("dep.py"), &body).unwrap();
    let diag = format!(
        " --> {}:5:3\n  File \"{}\", line 7, in run\n",
        src.join("main.rs").display(),
        lib.join("dep.py").display()
    );
    let out = extract_compiler_error_snippets(&root, &diag, None);
    assert!(out.contains("main.rs:1-10"), "{out}");
    assert!(out.contains(">   5: line5"), "{out}");
    assert!(!out.contains("dep.py"), "{out}");
    let _ = std::fs::remove_dir_all(&root);
}
