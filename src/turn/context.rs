use super::*;

/// Extracts `(normalized_path, span_key)` from a `read`, `edit`, or `write` tool call's JSON args
/// so `compact_messages_for_model` can supersede stale reads of the same file/region before `cutoff`.
pub(crate) fn extract_file_op_key(tool_name: &str, raw_args: &str) -> Option<(String, String)> {
    let kind = match tool_name.trim() {
        "read" | "read_file" | "cat" | "view" => "read",
        "edit" | "edit_file" | "replace" | "patch" | "write" | "write_file" => "mutate",
        _ => return None,
    };
    let val = serde_json::from_str::<serde_json::Value>(raw_args).ok()?;
    let raw_path = val
        .get("path")
        .or_else(|| val.get("file_path"))
        .or_else(|| val.get("file"))
        .and_then(|v| v.as_str())?
        .trim();
    if raw_path.is_empty() {
        return None;
    }
    let (base_path, inline_span) = match raw_path.rsplit_once(':') {
        Some((b, s))
            if !b.is_empty()
                && s.chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false) =>
        {
            (b.trim(), s.trim())
        }
        _ => (raw_path, ""),
    };
    if kind == "mutate" {
        return Some((base_path.to_string(), "*".to_string()));
    }
    let start = val
        .get("start_line")
        .or_else(|| val.get("offset"))
        .or_else(|| val.get("start"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let limit = val
        .get("limit")
        .or_else(|| val.get("num_lines"))
        .and_then(|v| v.as_u64());
    let end = val
        .get("end_line")
        .or_else(|| val.get("end"))
        .and_then(|v| v.as_u64())
        .or_else(|| limit.map(|l| start.max(1) + l.saturating_sub(1)))
        .unwrap_or(0);
    let span_key = if !inline_span.is_empty() {
        inline_span.to_string()
    } else if start == 0 && end == 0 {
        "*".to_string()
    } else {
        format!("{}-{}", start, end)
    };
    Some((base_path.to_string(), span_key))
}

pub(crate) fn compact_messages_for_model(
    messages: &[ChatMessage],
    is_local: bool,
    max_ctx_tokens: usize,
) -> Vec<ChatMessage> {
    let raw_tok = hud::estimate_messages_tokens(messages);
    let prune_budget = if max_ctx_tokens == 0 {
        16_000
    } else if is_local {
        // Local models degrade badly on truncated context, so skeletonizing early tool output
        // makes them forget prior work. Delay skeletonization to ~50% of the window (vs ~25%
        // for cloud) and cap it so small-window local models never get an oversized budget.
        (max_ctx_tokens / 2).clamp(8_000, 96_000)
    } else {
        (max_ctx_tokens / 4).clamp(4_000, 64_000)
    };
    let prune_old_tools = raw_tok >= prune_budget;
    let len = messages.len();
    let last_user_idx = messages
        .iter()
        .rposition(|m| {
            m.role == "user" && !m.content.as_deref().unwrap_or("").starts_with("[SPAVN ")
        })
        .unwrap_or_else(|| {
            messages
                .iter()
                .rposition(|m| m.role == "user")
                .unwrap_or(len)
        });
    // Anchor pruning & reasoning eviction to `last_user_idx` (stepping only every 16 messages
    // within marathon turns) so the prompt prefix stays 100% byte-identical across consecutive
    // tool calls and `llama-server` KV-cache never re-evaluates the active turn prefix.
    let turn_anchor = last_user_idx + ((len.saturating_sub(last_user_idx)) / 16) * 12;
    let cutoff = if prune_old_tools {
        if is_local {
            turn_anchor
        } else if raw_tok < (max_ctx_tokens * 60) / 100 {
            // Never shake tool outputs inside the active turn on large-window models while under 60% capacity.
            last_user_idx.min(len.saturating_sub(20))
        } else {
            len.saturating_sub(20).min(turn_anchor)
        }
    } else {
        0
    };
    // Keep `messages[0]` static across ALL models (local & cloud) so provider KV/prefix
    // caches from token 0 are never invalidated mid-session.
    let keep_reasoning_from = if is_local { turn_anchor } else { last_user_idx };
    // Supersede Pruning: identify `read` tool calls before `supersede_cutoff` whose target
    // file/region was later re-read or mutated (`edit`/`write`).
    // On cloud models under the prune budget (`!prune_old_tools`), skip mutating earlier tool
    // messages so provider prefix caches remain 100% byte-identical across turns.
    let supersede_cutoff = if is_local {
        turn_anchor
    } else if prune_old_tools {
        cutoff
    } else {
        0
    };
    let mut read_calls: Vec<(usize, String, String, String)> = Vec::new();
    let mut latest_full_op: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut latest_span_op: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::new();
    for (idx, m) in messages.iter().enumerate() {
        if m.role == "assistant" {
            if let Some(tcs) = &m.tool_calls {
                for tc in tcs {
                    let tname = tc.function.name.trim();
                    if let Some((base_path, span_key)) =
                        extract_file_op_key(tname, &tc.function.arguments)
                    {
                        if span_key == "*" {
                            latest_full_op.insert(base_path.clone(), idx);
                        }
                        latest_span_op.insert((base_path.clone(), span_key.clone()), idx);
                        if is_read_tool_name(tname) && idx < supersede_cutoff {
                            read_calls.push((idx, tc.id.clone(), base_path, span_key));
                        }
                    }
                }
            }
        }
    }
    let mut superseded_ids: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for (call_idx, call_id, base_path, span_key) in read_calls {
        let by_full = latest_full_op
            .get(&base_path)
            .map(|&later| later > call_idx)
            .unwrap_or(false);
        let by_span = latest_span_op
            .get(&(base_path.clone(), span_key))
            .map(|&later| later > call_idx)
            .unwrap_or(false);
        if by_full || by_span {
            superseded_ids.insert(call_id, base_path);
        }
    }

    messages
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            let mut cloned = m.clone();

            if idx < keep_reasoning_from {
                cloned.reasoning_content = None;
            }

            if m.role == "user" && idx != last_user_idx {
                if let Some(ref content) = cloned.content {
                    if content.contains("<active_skill") {
                        cloned.content = Some(evict_old_skill_blocks(content));
                    }
                }
            }
            if m.role == "tool" && idx < supersede_cutoff {
                if let Some(tc_id) = m.tool_call_id.as_deref() {
                    if let Some(path_label) = superseded_ids.get(tc_id) {
                        cloned.content = Some(format!(
                            "[SPAVN Supersede Prune: Older read of `{}` superseded by newer read/edit in context]",
                            path_label
                        ));
                        return cloned;
                    }
                }
            }
            if idx > 0 && idx < cutoff {
                if m.role == "tool" {
                    if let Some(content) = &m.content {
                        if content.len() > 600 {
                            let head = safe_utf8_prefix(content, 260);
                            let tail = safe_utf8_suffix(content, 160);
                            let skeleton = extract_compact_ast_skeleton(content);
                            cloned.content = Some(format!(
                                "{}\n...[SPAVN Context Compactor: {} bytes pruned from older turn{}]...\n{}",
                                head,
                                content.len().saturating_sub(420),
                                skeleton,
                                tail
                            ));
                        }
                    }
                } else if m.role == "assistant" {
                    if let Some(tcs) = &mut cloned.tool_calls {
                        for tc in tcs.iter_mut() {
                            if tc.function.arguments.len() > 800 {
                                let path_hint = serde_json::from_str::<serde_json::Value>(
                                    &tc.function.arguments,
                                )
                                .ok()
                                .and_then(|v| {
                                    v.get("path")
                                        .or_else(|| v.get("command"))
                                        .and_then(|s| s.as_str())
                                        .map(|s| safe_utf8_prefix(s, 120).to_string())
                                })
                                .unwrap_or_default();
                                let orig_arg_bytes = tc.function.arguments.len();
                                tc.function.arguments = match tc.function.name.as_str() {
                                    "edit" => serde_json::json!({
                                        "path": path_hint,
                                        "old_text": "[SPAVN_HISTORY_OMITTED: already applied]",
                                        "new_text": "[SPAVN_HISTORY_OMITTED: already applied]"
                                    }),
                                    "write" => serde_json::json!({
                                        "path": path_hint,
                                        "content": format!(
                                            "[SPAVN_HISTORY_OMITTED: {} bytes already written to disk]",
                                            orig_arg_bytes
                                        )
                                    }),
                                    "bash" => serde_json::json!({
                                        "command": path_hint
                                    }),
                                    _ => serde_json::json!({
                                        "path": path_hint
                                    }),
                                }
                                .to_string();
                            }
                        }
                    }
                }
            }
            cloned
        })
        .collect()
}

/// Canonicalizes a tool call into `name:canonical_json_args` so key-order permutations
/// and whitespace differences match identically. Transparent meta-tools (`memory`, `skill`)
/// return `None` so they never reset the consecutive repeat chain.
pub(crate) fn canonical_tool_call_sig(name: &str, raw_args: &str) -> Option<String> {
    let trimmed_name = name.trim();
    if matches!(trimmed_name, "memory" | "skill" | "recall_memory") {
        return None;
    }
    let canon_args = serde_json::from_str::<serde_json::Value>(raw_args.trim())
        .ok()
        .and_then(|v| serde_json::to_string(&v).ok())
        .unwrap_or_else(|| raw_args.trim().to_string());
    Some(format!("{}:{}", trimmed_name, canon_args))
}

/// Extracts up to 8 structural AST signature lines (`fn`, `struct`, `def`, `class`, `interface`)
/// from the middle of a large tool output before it gets compacted so symbol names and line numbers survive.
pub(super) fn extract_compact_ast_skeleton(content: &str) -> String {
    let mut sigs = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        let body = match trimmed.split_once(':') {
            Some((num, rest)) if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) => {
                rest.trim()
            }
            _ => trimmed,
        };
        if body.starts_with("pub fn ")
            || body.starts_with("fn ")
            || body.starts_with("pub async fn ")
            || body.starts_with("async fn ")
            || body.starts_with("pub struct ")
            || body.starts_with("struct ")
            || body.starts_with("pub enum ")
            || body.starts_with("enum ")
            || body.starts_with("pub trait ")
            || body.starts_with("trait ")
            || body.starts_with("def ")
            || body.starts_with("async def ")
            || body.starts_with("class ")
            || body.starts_with("export function ")
            || body.starts_with("function ")
            || body.starts_with("export interface ")
            || body.starts_with("interface ")
        {
            let short: String = trimmed.chars().take(80).collect();
            sigs.push(short);
            if sigs.len() >= 8 {
                break;
            }
        }
    }
    if sigs.is_empty() {
        String::new()
    } else {
        format!(" | AST Signatures: {}", sigs.join(" ; "))
    }
}

pub(super) fn maybe_shake_older_tool_outputs(
    messages: &mut [ChatMessage],
    session_file: &std::path::PathBuf,
) -> bool {
    let active_u_idx = messages
        .iter()
        .rposition(|m| {
            m.role == "user" && !m.content.as_deref().unwrap_or("").starts_with("[SPAVN ")
        })
        .unwrap_or(messages.len());
    let total = messages.len();
    let mut shaken_any = false;
    for (idx, m) in messages.iter_mut().enumerate().skip(1) {
        if m.role != "tool" {
            continue;
        }
        let in_tail = idx >= active_u_idx;
        // Inside the active turn only oversized results go, and the two newest always stay: they
        // are what the model is currently reasoning over. Without this pass, output that arrives
        // mid-turn (after the tail boundary) is never shaken at all.
        if in_tail && idx + 2 >= total {
            continue;
        }
        let threshold = if in_tail {
            spavn::spill::TAIL_TOOL_MAX_BYTES
        } else {
            3200
        };
        let shaken = match m.content.as_deref() {
            Some(c)
                if c.len() > threshold
                    && !c.contains("[SPAVN Shaken")
                    && !c.contains("...[Compacted") =>
            {
                Some(spavn::spill::shake_tool_text("shaken-turn", c, 900, 500))
            }
            _ => None,
        };
        if let Some(s) = shaken {
            m.content = Some(s);
            shaken_any = true;
        }
    }
    if shaken_any {
        rewrite_session(session_file, messages);
    }
    shaken_any
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_context_window(
    step_endpoint: &ModelEndpoint,
    messages: &mut Vec<ChatMessage>,
    session_file: &std::path::PathBuf,
    max_ctx_tokens: usize,
    total_turn_steps: usize,
    last_observed_total_tokens: &mut usize,
    file_read_spans: &mut std::collections::HashMap<String, Vec<String>>,
    ctx: &mut ToolContext,
    quiet: bool,
) -> (Vec<ChatMessage>, usize) {
    let mut view_messages =
        compact_messages_for_model(messages, step_endpoint.is_local(), max_ctx_tokens);
    let mut view_tok = hud::estimate_messages_tokens(&view_messages);
    let mut effective_tok = view_tok.max(*last_observed_total_tokens);
    let is_free = step_endpoint.is_free_tier();
    let token_cap = tier_token_cap(is_free, max_ctx_tokens);
    let compact_threshold = hard_compact_threshold(max_ctx_tokens, token_cap);
    let shake_threshold =
        turn_start_shake_threshold(step_endpoint.is_local(), is_free, max_ctx_tokens);

    if total_turn_steps == 0
        && effective_tok >= shake_threshold
        && maybe_shake_older_tool_outputs(messages, session_file)
    {
        view_messages =
            compact_messages_for_model(messages, step_endpoint.is_local(), max_ctx_tokens);
        view_tok = hud::estimate_messages_tokens(&view_messages);
        *last_observed_total_tokens = (*last_observed_total_tokens).min(view_tok);
        effective_tok = view_tok;
    }

    if should_full_compact(
        total_turn_steps,
        effective_tok,
        messages.len(),
        compact_threshold,
    ) {
        let raw_before_tok = hud::estimate_messages_tokens(messages).max(effective_tok);
        let _ = spavn::session::archive_session_before_compact(session_file);
        perform_auto_compact(step_endpoint, messages);
        rewrite_session(session_file, messages);
        *last_observed_total_tokens = 0;
        file_read_spans.clear();
        ctx.read_ranges.clear();
        view_messages =
            compact_messages_for_model(messages, step_endpoint.is_local(), max_ctx_tokens);
        view_tok = hud::estimate_messages_tokens(&view_messages);
        if !quiet {
            let saved_pct = (raw_before_tok.saturating_sub(view_tok) * 100) / raw_before_tok.max(1);
            println!(
                "\n{}╰─ ⚡ {}: {} → {} (%{} {}){}",
                GREEN,
                tr_en(
                    "[SPAVN Auto-Compact sonrası işlem otomatik devam ediyor]",
                    "[SPAVN Auto-Continuing after context compaction]"
                ),
                hud::format_token_short(raw_before_tok),
                hud::format_token_short(view_tok),
                saved_pct,
                tr_en("tasarruf", "saved"),
                RESET
            );
        }
    }

    inject_runtime_access_context(&mut view_messages, ctx.access, ctx.phase, &ctx.default_host);
    inject_context_notes(&mut view_messages, ctx.session_path.as_deref());
    let view_tok = hud::estimate_messages_tokens(&view_messages);
    (view_messages, view_tok)
}

/// Appends the session's persistent context notebook (if any) to the ephemeral system prompt.
/// The note is stored next to the session JSONL and is never rewritten into message history, so
/// editing it cannot mutate past turns or break session replay.
fn inject_context_notes(view_messages: &mut [ChatMessage], session_path: Option<&std::path::Path>) {
    let Some(session) = session_path else {
        return;
    };
    let Some(notes) = spavn::session::load_session_context_notes(session) else {
        return;
    };
    const MARKER: &str = "\n\n## Session Context Notes\n";
    if let Some(sys) = view_messages.iter_mut().find(|m| m.role == "system") {
        let mut content = sys.content.clone().unwrap_or_default();
        if let Some(pos) = content.find(MARKER) {
            content.truncate(pos);
        }
        content.push_str(MARKER);
        content.push_str(&notes);
        sys.content = Some(content);
    }
}

#[cfg(test)]
mod context_notes_tests {
    use super::*;

    #[test]
    fn session_context_notes_are_injected_without_mutating_history() {
        let dir = std::env::temp_dir().join(format!(
            "spavn-notes-view-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let session = dir.join("session-test.jsonl");
        spavn::session::save_session_context_notes(&session, "remember the parity plan").unwrap();
        let mut msgs = vec![
            ChatMessage::system("base prompt"),
            ChatMessage::user("hello"),
        ];
        inject_context_notes(&mut msgs, Some(&session));
        let sys = msgs[0].content.clone().unwrap_or_default();
        assert!(sys.contains("## Session Context Notes"), "{sys}");
        assert!(sys.contains("remember the parity plan"), "{sys}");
        assert_eq!(msgs.len(), 2, "injection must not append history entries");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod shake_tests {
    use super::*;

    fn tool_msg(id: &str, len: usize) -> ChatMessage {
        ChatMessage::tool_result(id, "read", "x".repeat(len))
    }

    #[test]
    fn mid_turn_oversize_results_are_shaken_but_the_newest_two_stay() {
        // The flood that pushed a 1M-token session to 4.5M arrived *after* the last user message,
        // i.e. inside the span the old pass skipped entirely.
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("do the work"),
            tool_msg("tc1", 200_000),
            tool_msg("tc2", 200_000),
            tool_msg("tc3", 200_000),
            tool_msg("tc4", 200_000),
        ];
        let path = std::env::temp_dir().join(format!("spavn-shake-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert!(maybe_shake_older_tool_outputs(&mut msgs, &path));
        assert!(msgs[2]
            .content
            .as_deref()
            .unwrap()
            .contains("[SPAVN Shaken"));
        assert!(msgs[3]
            .content
            .as_deref()
            .unwrap()
            .contains("[SPAVN Shaken"));
        assert_eq!(msgs[4].content.as_deref().unwrap().len(), 200_000);
        assert_eq!(msgs[5].content.as_deref().unwrap().len(), 200_000);
        // Second pass must be a no-op: the marker is the idempotence key.
        assert!(!maybe_shake_older_tool_outputs(&mut msgs, &path));
        let _ = std::fs::remove_file(&path);
    }
}
