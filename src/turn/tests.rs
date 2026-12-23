use spavn::harness::is_premature_stop;

#[test]
fn detects_announcements_not_final_answers() {
    for yes in ["Next step:", "Adım 1:", "Continuing...", "Devam ediyorum…"] {
        assert!(is_premature_stop(yes), "{yes}");
    }
    for no in [
        "Done. Let me know if you need anything else.",
        "Bitti. Başka bir şey ister misin?",
        "Tamamlandı, testler geçiyor.",
        "Which file should I edit?",
        "### Değişiklikler:\n- `src/main.rs` güncellendi.\n- `src/router.rs` düzeltildi.",
        "Örnek:\n```rust\nfn main() {}\n```",
    ] {
        assert!(!is_premature_stop(no), "{no}");
    }
}

#[test]
fn queue_and_steer_pop_last_for_live_edit_and_cancel() {
    spavn::state::clear_queued_messages();
    spavn::state::clear_steer_messages();
    spavn::state::push_queued_message("ilk görev".to_string());
    spavn::state::push_queued_message("ikinci görev".to_string());
    assert_eq!(
        spavn::state::peek_last_pending_message(),
        Some((false, "ikinci görev".to_string()))
    );
    assert_eq!(
        spavn::state::pop_last_pending_message(),
        Some((false, "ikinci görev".to_string()))
    );
    spavn::state::push_steer_message("acil müdahale".to_string());
    assert_eq!(
        spavn::state::pop_last_pending_message(),
        Some((true, "acil müdahale".to_string()))
    );
    assert_eq!(
        spavn::state::pop_last_pending_message(),
        Some((false, "ilk görev".to_string()))
    );
    assert_eq!(spavn::state::pop_last_pending_message(), None);
}

#[test]
fn local_compact_messages_preserves_kv_prefix_across_turn_steps() {
    use spavn::router::ChatMessage;
    let mut msgs = vec![
        ChatMessage::system("system prompt".to_string()),
        ChatMessage::user("first task".to_string()),
    ];
    let make_assistant = |txt: String, reasoning: String| ChatMessage {
        role: "assistant".to_string(),
        content: Some(txt),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        thought_signature: None,
        reasoning_content: Some(reasoning),
    };
    for i in 0..8 {
        msgs.push(make_assistant(format!("step {i}"), "r".repeat(4000)));
        msgs.push(ChatMessage::tool_result(
            format!("call_{i}"),
            "read",
            "x".repeat(6000),
        ));
    }
    msgs.push(ChatMessage::user(
        "second task: audit commit and fix test".to_string(),
    ));
    for step in 0..5 {
        msgs.push(make_assistant(
            format!("active step {step}"),
            format!("thinking {step}"),
        ));
        msgs.push(ChatMessage::tool_result(
            format!("active_call_{step}"),
            "read",
            "y".repeat(1200),
        ));
    }
    let view_a = super::compact_messages_for_model(&msgs, true, 131_072);
    // Append one more assistant + tool step in the same turn
    msgs.push(make_assistant(
        "active step 5".to_string(),
        "thinking 5".to_string(),
    ));
    msgs.push(ChatMessage::tool_result(
        "active_call_5".to_string(),
        "read",
        "y".repeat(1200),
    ));
    let view_b = super::compact_messages_for_model(&msgs, true, 131_072);
    assert_eq!(view_a.len() + 2, view_b.len());
    for i in 0..view_a.len() {
        assert_eq!(
            view_a[i].content, view_b[i].content,
            "KV prefix content mutated at message index {i}"
        );
        assert_eq!(
            view_a[i].reasoning_content, view_b[i].reasoning_content,
            "KV prefix reasoning_content mutated at message index {i}"
        );
    }
}

#[test]
fn local_prune_budget_keeps_full_tool_output_until_50pct_window() {
    // Regression: local models used to skeletonize prior tool output at ~25% of the window,
    // hiding the very content they need to reason about and forgetting earlier work. The
    // budget must now be ~50% of the window for local models (cloud stays at ~25%).
    use spavn::router::ChatMessage;
    let mut msgs = vec![ChatMessage::system("sys".to_string())];
    // ~190k chars -> estimate ~50k tokens. That sits ABOVE the old local budget (32768,
    // 25% of a 131072 window) but BELOW the new one (~65536, 50%). Old behavior would
    // skeletonize here and forget; the fix keeps it full.
    for i in 0..160 {
        msgs.push(ChatMessage::user(format!("q{i}")));
        msgs.push(ChatMessage {
            role: "assistant".to_string(),
            content: Some("ok".to_string()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            thought_signature: None,
            reasoning_content: None,
        });
        msgs.push(ChatMessage::tool_result(
            format!("c{i}"),
            "read",
            "x".repeat(1200),
        ));
    }
    // 40 * 1200 = 48000 tool chars; add enough to push raw estimate near/above the old 32k
    // threshold but below the new ~65k local budget.
    let view = super::compact_messages_for_model(&msgs, true, 131_072);
    // The bulk of early tool results must NOT be skeletonized (no "[SPAVN Shaken" marker).
    let skeleton_count: usize = view
        .iter()
        .filter(|m| {
            m.content
                .as_deref()
                .map(|c| c.contains("[SPAVN Context Compactor"))
                .unwrap_or(false)
        })
        .count();
    assert!(
        skeleton_count <= 2,
        "local model skeletonized too early: {skeleton_count} tool outputs truncated"
    );
}

#[test]
fn proportional_midpoint_prune_budget_applies_to_local_and_cloud() {
    // Both local and cloud models prune proportionally at 50% of their declared context window
    // (capped at 345k): ~240k tokens stays intact on a 1M window and skeletonizes on a 200k window (midpoint 100k).
    use spavn::router::ChatMessage;
    let build_msgs = |turns: usize, payload_len: usize| {
        let mut msgs = vec![ChatMessage::system("sys".to_string())];
        for i in 0..turns {
            msgs.push(ChatMessage::user(format!("q{i}")));
            msgs.push(ChatMessage {
                role: "assistant".to_string(),
                content: Some("ok".to_string()),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                thought_signature: None,
                reasoning_content: None,
            });
            msgs.push(ChatMessage::tool_result(
                format!("c{i}"),
                "read",
                "x".repeat(payload_len),
            ));
        }
        msgs
    };
    let count_pruned = |view: &[ChatMessage]| -> usize {
        view.iter()
            .filter(|m| {
                m.content
                    .as_deref()
                    .map(|c| c.contains("[SPAVN Context Compactor"))
                    .unwrap_or(false)
            })
            .count()
    };

    let msgs_240k = build_msgs(300, 3_200);
    for is_local in [false, true] {
        // 1M window (midpoint capped at 345k): ~240k tokens must stay unpruned.
        let view_1m = super::compact_messages_for_model(&msgs_240k, is_local, 1_000_000);
        assert_eq!(
            count_pruned(&view_1m),
            0,
            "1M window (capped at 345k) must preserve prefix at ~240k tokens (is_local={is_local})"
        );

        // 200k window (50% midpoint = 100k): ~240k tokens crosses 50% -> skeletonizes.
        let view_200k = super::compact_messages_for_model(&msgs_240k, is_local, 200_000);
        assert!(
            count_pruned(&view_200k) > 10,
            "200k window (midpoint 100k) should skeletonize past ~240k tokens (is_local={is_local})"
        );
    }
}
#[test]
fn supersede_prune_replaces_stale_reads_before_turn_anchor() {
    use spavn::router::{ChatMessage, ToolCall, ToolFunction};
    let call = |id: &str, name: &str, args: &str| ChatMessage {
        role: "assistant".to_string(),
        content: None,
        tool_calls: Some(vec![ToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: ToolFunction {
                name: name.to_string(),
                arguments: args.to_string(),
            },
            thought_signature: None,
        }]),
        tool_call_id: None,
        name: None,
        thought_signature: None,
        reasoning_content: None,
    };
    let msgs = vec![
        ChatMessage::system("sys".to_string()),
        ChatMessage::user("first turn".to_string()),
        call(
            "c1",
            "read",
            r#"{"path":"src/foo.rs","start_line":1,"end_line":50}"#,
        ),
        ChatMessage::tool_result("c1", "read", "old file body".repeat(100)),
        ChatMessage::user("second turn".to_string()),
        call(
            "c2",
            "edit",
            r#"{"path":"src/foo.rs","old_text":"a","new_text":"b"}"#,
        ),
        ChatMessage::tool_result("c2", "edit", "Successfully edited src/foo.rs".to_string()),
    ];
    let compacted = super::compact_messages_for_model(&msgs, true, 131_072);
    assert!(
        compacted[3]
            .content
            .as_deref()
            .unwrap_or("")
            .contains("Supersede Prune"),
        "expected stale read to be superseded: {:?}",
        compacted[3].content
    );

    // Cloud models under the prune budget must NOT mutate earlier tool reads or messages[0],
    // keeping provider prefix caches 100% byte-identical.
    let cloud_view = super::compact_messages_for_model(&msgs, false, 1_000_000);
    assert_eq!(cloud_view[0].content, msgs[0].content);
    assert_eq!(cloud_view[3].content, msgs[3].content);
}

#[test]
fn canonical_tool_call_sig_normalizes_json_and_skips_transparent_tools() {
    let s1 = super::canonical_tool_call_sig("read", r#"{"path":"a.rs","start_line":1}"#);
    let s2 = super::canonical_tool_call_sig("read", r#"{"start_line": 1, "path": "a.rs"}"#);
    assert_eq!(s1, s2);
    assert!(super::canonical_tool_call_sig("memory", r#"{"op":"recall","query":"x"}"#).is_none());
    assert!(super::canonical_tool_call_sig("skill", r#"{"name":"rust"}"#).is_none());
}

#[test]
fn loop_guard_thresholds_and_decisions_match_policy() {
    use spavn::harness::{
        evaluate_loop_guard, LoopGuardDecision, LOOP_GUARD_BLOCK_THRESHOLD,
        LOOP_GUARD_STOP_THRESHOLD, LOOP_GUARD_WARN_THRESHOLD,
    };

    assert_eq!(evaluate_loop_guard(1), LoopGuardDecision::Allow);
    assert_eq!(evaluate_loop_guard(2), LoopGuardDecision::Allow);
    assert_eq!(
        evaluate_loop_guard(LOOP_GUARD_WARN_THRESHOLD),
        LoopGuardDecision::Warn
    );
    assert_eq!(
        evaluate_loop_guard(LOOP_GUARD_BLOCK_THRESHOLD),
        LoopGuardDecision::Block
    );
    assert_eq!(evaluate_loop_guard(5), LoopGuardDecision::Block);
    assert_eq!(
        evaluate_loop_guard(LOOP_GUARD_STOP_THRESHOLD),
        LoopGuardDecision::StopTurn
    );
    assert_eq!(evaluate_loop_guard(7), LoopGuardDecision::StopTurn);
}

#[test]
fn verification_level_lifecycle_in_turn() {
    use spavn::harness::{classify_verification_command, VerificationLevel};

    let mut highest = VerificationLevel::None;
    let modified_files = vec!["src/main.rs".to_string()];

    // Edit occurred -> level is None
    assert_eq!(highest, VerificationLevel::None);

    // cargo check succeeds -> upgraded to Compile
    let lvl1 = classify_verification_command("cargo check", &modified_files);
    if lvl1 > highest {
        highest = lvl1;
    }
    assert_eq!(highest, VerificationLevel::Compile);

    // cargo test succeeds -> upgraded to Test
    let lvl2 = classify_verification_command("cargo test", &modified_files);
    if lvl2 > highest {
        highest = lvl2;
    }
    assert_eq!(highest, VerificationLevel::Test);

    // curl smoke check succeeds -> upgraded to Runtime
    let lvl3 = classify_verification_command("curl -s http://localhost:8080", &modified_files);
    if lvl3 > highest {
        highest = lvl3;
    }
    assert_eq!(highest, VerificationLevel::Runtime);

    // Another file edit occurs -> reset back to None!
    highest = VerificationLevel::None;
    assert_eq!(highest, VerificationLevel::None);
}

#[test]
fn regression_loop_guard_resets_on_mutation_and_does_not_double_count() {
    use spavn::harness::{evaluate_loop_guard, LoopGuardDecision};

    let mut canonical_sig_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    // 1. Initial read on calc.py
    let sig1 = "read:calc.py".to_string();
    let c1 = {
        let entry = canonical_sig_counts.entry(sig1.clone()).or_insert(0);
        *entry += 1;
        *entry
    };
    assert_eq!(c1, 1);
    assert_eq!(evaluate_loop_guard(c1), LoopGuardDecision::Allow);

    // 2. Intervening edit on calc.py -> resets non-mutation sigs for calc.py
    let p_str = "calc.py";
    super::reset_stale_sigs_after_mutation(&mut canonical_sig_counts, p_str, p_str);
    assert!(!canonical_sig_counts.contains_key("read:calc.py"));

    // 3. Read on test_calc.py
    let sig_test = "read:test_calc.py".to_string();
    let c_test = {
        let entry = canonical_sig_counts.entry(sig_test.clone()).or_insert(0);
        *entry += 1;
        *entry
    };
    assert_eq!(c_test, 1);
    assert_eq!(evaluate_loop_guard(c_test), LoopGuardDecision::Allow);

    // 4. Bash test execution (no mutation on calc.py)

    // 5. Subsequent read on calc.py
    let c2 = {
        let entry = canonical_sig_counts.entry(sig1.clone()).or_insert(0);
        *entry += 1;
        *entry
    };
    // Count must be 1, NOT 4!
    assert_eq!(c2, 1);
    assert_eq!(evaluate_loop_guard(c2), LoopGuardDecision::Allow);
}

#[test]
fn regression_loop_guard_catches_identical_and_ping_pong_mutation_loops() {
    use spavn::harness::{evaluate_loop_guard, LoopGuardDecision};

    let mut canonical_sig_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut last_tool_sig = String::new();
    let mut repeat_count = 0usize;

    let edit_a = super::canonical_tool_call_sig(
        "edit",
        r##"{"path":"/repo/Makefile","start_line":1,"end_line":20,"new_text":"all: build"}"##,
    )
    .unwrap();
    let edit_b = super::canonical_tool_call_sig(
        "edit",
        r##"{"path":"/repo/README.md","start_line":1,"end_line":20,"new_text":"# OS"}"##,
    )
    .unwrap();

    let mut step = |sig: &str, path: &str| -> (usize, usize, LoopGuardDecision) {
        let seen = canonical_sig_counts.get(sig).copied().unwrap_or(0);
        if sig == last_tool_sig {
            repeat_count += 1;
        } else {
            last_tool_sig = sig.to_string();
            repeat_count = seen;
        }
        let count = {
            let entry = canonical_sig_counts.entry(sig.to_string()).or_insert(0);
            *entry += 1;
            *entry
        };
        let decision = evaluate_loop_guard(count);
        if matches!(decision, LoopGuardDecision::Allow | LoopGuardDecision::Warn) {
            super::reset_stale_sigs_after_mutation(&mut canonical_sig_counts, path, path);
        }
        (count, repeat_count, decision)
    };

    // Ping-pong round 1: A -> B
    assert_eq!(
        step(&edit_a, "/repo/Makefile"),
        (1, 0, LoopGuardDecision::Allow)
    );
    assert_eq!(
        step(&edit_b, "/repo/README.md"),
        (1, 0, LoopGuardDecision::Allow)
    );

    // Ping-pong round 2: A -> B (1st repeat)
    assert_eq!(
        step(&edit_a, "/repo/Makefile"),
        (2, 1, LoopGuardDecision::Allow)
    );
    assert_eq!(
        step(&edit_b, "/repo/README.md"),
        (2, 1, LoopGuardDecision::Allow)
    );

    // Ping-pong round 3: A -> B (2nd repeat -> escalation threshold + Warn)
    assert_eq!(
        step(&edit_a, "/repo/Makefile"),
        (3, 2, LoopGuardDecision::Warn)
    );
    assert_eq!(
        step(&edit_b, "/repo/README.md"),
        (3, 2, LoopGuardDecision::Warn)
    );

    // Ping-pong round 4: A -> B (blocked!)
    assert_eq!(
        step(&edit_a, "/repo/Makefile"),
        (4, 3, LoopGuardDecision::Block)
    );
    assert_eq!(
        step(&edit_b, "/repo/README.md"),
        (4, 3, LoopGuardDecision::Block)
    );

    // Continued attempts hit StopTurn at 6
    assert_eq!(
        step(&edit_a, "/repo/Makefile"),
        (5, 4, LoopGuardDecision::Block)
    );
    assert_eq!(
        step(&edit_a, "/repo/Makefile"),
        (6, 5, LoopGuardDecision::StopTurn)
    );
}

#[test]
fn extract_file_op_key_distinguishes_disjoint_spans_and_aliases() {
    let k1 = super::extract_file_op_key(
        "read",
        r#"{"path":"backend/semantic_read.py","start_line":1,"end_line":60}"#,
    );
    let k2 = super::extract_file_op_key("read", r#"{"path":"backend/semantic_read.py:128-149"}"#);
    let k3 = super::extract_file_op_key(
        "read",
        r#"{"path":"backend/semantic_read.py","offset":200,"limit":50}"#,
    );
    assert_eq!(
        k1,
        Some(("backend/semantic_read.py".to_string(), "1-60".to_string()))
    );
    assert_eq!(
        k2,
        Some((
            "backend/semantic_read.py".to_string(),
            "128-149".to_string()
        ))
    );
    assert_eq!(
        k3,
        Some((
            "backend/semantic_read.py".to_string(),
            "200-249".to_string()
        ))
    );
}

#[test]
fn runtime_access_context_tracks_mode_transitions_and_preserves_security_bounds() {
    let mut msgs = vec![
        super::ChatMessage::system("base system prompt"),
        super::ChatMessage::user("run command"),
    ];
    super::inject_runtime_access_context(
        &mut msgs,
        spavn::tools::AccessMode::Auto,
        spavn::spavn_engine::AgentPhase::Code,
        "local",
    );
    let auto_sys = msgs[0].content.as_deref().unwrap_or("");
    assert!(auto_sys.contains("Current Access Mode: `AUTO`"));
    assert!(auto_sys.contains("Active Default Host: `local`"));
    assert!(!auto_sys.contains("Current Access Mode: `SOVEREIGN`"));

    // Switching to SOVEREIGN replaces the previous runtime block cleanly (no duplication)
    // and explicitly preserves the runtime security boundary.
    super::inject_runtime_access_context(
        &mut msgs,
        spavn::tools::AccessMode::Sovereign,
        spavn::spavn_engine::AgentPhase::Code,
        "pi",
    );
    let sov_sys = msgs[0].content.as_deref().unwrap_or("");
    assert_eq!(sov_sys.matches("## Runtime Access Mode").count(), 1);
    assert!(sov_sys.contains("Current Access Mode: `SOVEREIGN`"));
    assert!(sov_sys.contains("Active Default Host: `pi`"));
    assert!(sov_sys.contains("superseded"));
    assert!(sov_sys.contains("Security boundary"));
}

#[test]
fn quiet_progress_line_is_single_line_and_bounded() {
    let long = format!("bash go test\n-v\t{}", "x".repeat(300));
    let line = super::format_quiet_progress_line("tool", 4, &long);
    assert!(line.starts_with("[spavn:progress] step=4 phase=tool bash go test -v "));
    assert!(!line.contains('\n'));
    assert!(line.len() <= 210);
    assert_eq!(
        super::format_quiet_progress_line("llm", 1, ""),
        "[spavn:progress] step=1 phase=llm"
    );
}

#[test]
fn investigation_budget_locks_diagnosis_and_allows_only_mutations() {
    // Cloud: soft 16, hard 64; local: soft 8, hard 12.
    assert!(!super::investigation_nudge_due(15, false));
    assert!(super::investigation_nudge_due(16, false));
    assert!(!super::investigation_nudge_due(17, false));
    assert!(super::investigation_nudge_due(20, false));
    assert!(!super::investigation_nudge_due(64, false));
    assert!(!super::investigation_hard_locked(63, false));
    assert!(super::investigation_hard_locked(64, false));

    assert!(super::investigation_nudge_due(8, true));
    assert!(!super::investigation_nudge_due(12, true));
    assert!(!super::investigation_hard_locked(11, true));
    assert!(super::investigation_hard_locked(12, true));

    for allowed in [
        "edit",
        "write",
        "replace",
        "edit_file",
        "write_file",
        "todo",
    ] {
        assert!(
            super::investigation_tool_allowed_when_locked(allowed),
            "{allowed} should stay allowed"
        );
    }
    for blocked in [
        "read",
        "grep",
        "glob",
        "bash",
        "ast_grep",
        "lsp",
        "web_search",
    ] {
        assert!(
            !super::investigation_tool_allowed_when_locked(blocked),
            "{blocked} should be locked at the hard limit"
        );
    }
}

#[test]
fn empty_stop_nudge_guides_large_file_splitting_after_long_reasoning() {
    let empty = super::build_empty_stop_nudge(0);
    assert!(empty.contains("empty response"));
    let short = super::build_empty_stop_nudge(120);
    assert!(short.contains("internal reasoning"));
    assert!(!short.contains("split it into smaller"));
    let long = super::build_empty_stop_nudge(2500);
    assert!(long.contains("split it into smaller"));
    assert!(long.contains("`write`"));
}

#[test]
fn repeated_call_with_a_new_result_is_not_a_loop() {
    use std::collections::HashMap;
    let (mut last, mut sigs, mut fails) = (HashMap::new(), HashMap::new(), HashMap::new());
    let key = "bash:{\"command\":\"pytest\"}";
    let call = ("bash", key, "pytest");
    sigs.insert(key.to_string(), 3usize);
    fails.insert(key.to_string(), 3usize);
    fails.insert("err_target:bash:pytest".to_string(), 3);
    fails.insert("bash:pytest:3 failed".to_string(), 3);
    fails.insert("err_target:read:a.rs".to_string(), 2);
    let mut note = |out: &str, sigs: &mut _, fails: &mut _| {
        super::note_call_result(&mut last, sigs, fails, call, out)
    };
    assert!(!note("3 failed", &mut sigs, &mut fails));
    assert!(!note("3 failed", &mut sigs, &mut fails));
    assert_eq!(sigs[key], 3, "same output keeps counting");
    assert!(note("1 failed", &mut sigs, &mut fails));
    assert_eq!(sigs[key], 1);
    assert_eq!(fails.len(), 1, "{fails:?}");
    assert!(!note("[SPAVN Read Dedup: x]", &mut sigs, &mut fails));
}

#[test]
fn an_edit_lets_the_same_test_command_run_again() {
    let mut sigs = std::collections::HashMap::from([
        ("bash:{\"command\":\"cargo test\"}".to_string(), 5usize),
        ("edit:{\"path\":\"a.rs\"}".to_string(), 2),
    ]);
    super::reset_stale_sigs_after_mutation(&mut sigs, "a.rs", "/w/a.rs");
    assert_eq!(sigs.len(), 1);
    assert!(sigs.keys().all(|k| k.starts_with("edit:")));
}
