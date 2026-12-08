use spavn::config::{load_user_config, tr_en};
use spavn::harness::*;
use spavn::hud::{
    render_assistant_footer, render_assistant_header, term_size, truncate_ansi_to_width,
    truncate_ansi_to_width_middle, visible_width, LiveSpinner, MarkdownStreamRenderer,
};
use spavn::router::{resolve_endpoint, stream_chat_completion, ChatMessage, ModelEndpoint};
use spavn::session::{
    append_message, evict_old_skill_blocks, perform_manual_compact, rewrite_session,
    safe_utf8_prefix, safe_utf8_suffix, summarize_tool_args, tool_progress_target,
};
use spavn::state::{
    advance_live_tasks_on_tool, clear_finished_live_tasks, clear_interrupted, cost_limit_exceeded,
    is_interrupted, pop_steer_messages, sync_live_tasks_from_text, take_soft_stop,
};
use spavn::tools::{execute_tool, AccessMode, ToolContext};
use spavn::{hud, tools};
use std::cell::RefCell;
use std::path::PathBuf;

pub(crate) const CYAN: &str = "\x1b[36m";
pub(crate) const DIM: &str = "\x1b[2m";
pub(crate) const BOLD: &str = "\x1b[1m";
pub(crate) const GREEN: &str = "\x1b[32m";
pub(crate) const YELLOW: &str = "\x1b[33m";
pub(crate) const MAGENTA: &str = "\x1b[35m";
pub(crate) const RED: &str = "\x1b[31m";
pub(crate) const RESET: &str = "\x1b[0m";

/// Local model context guard: max read-only file reads executed per agent turn.
/// Beyond this budget the turn stops dispatching reads and asks the model to analyze
/// what it already gathered, avoiding local KV-cache prefill stalls on huge parallel reads.
pub(crate) const LOCAL_READ_BUDGET: usize = 5;

pub(crate) fn is_read_tool_name(name: &str) -> bool {
    matches!(
        name.trim().to_lowercase().as_str(),
        "read" | "read_file" | "cat" | "view"
    )
}

pub(crate) fn is_mutation_tool_name(name: &str) -> bool {
    matches!(
        name.trim().to_lowercase().as_str(),
        "edit" | "edit_file" | "replace" | "patch" | "write" | "write_file"
    )
}

/// Clears cached read/search/inspection signatures referencing a mutated path so a
/// post-edit re-read is never treated as a loop, while preserving `edit`/`write`
/// mutation signatures so identical or ping-pong (`A -> B -> A -> B`) edit loops
/// still trip `LoopGuard` and local escalation.
pub(crate) fn reset_stale_sigs_after_mutation(
    canonical_sig_counts: &mut std::collections::HashMap<String, usize>,
    p_str: &str,
    resolved_p: &str,
) {
    canonical_sig_counts.retain(|k, _| {
        let tool_prefix = k.split_once(':').map(|(t, _)| t).unwrap_or("");
        if is_mutation_tool_name(tool_prefix) {
            return true;
        }
        let matches_raw = !p_str.is_empty() && k.contains(p_str);
        let matches_resolved = !resolved_p.is_empty() && k.contains(resolved_p);
        !matches_raw && !matches_resolved
    });
}

pub(crate) fn is_fast_inline_tool(name: &str) -> bool {
    matches!(
        name.trim().to_lowercase().as_str(),
        "read"
            | "read_file"
            | "cat"
            | "view"
            | "edit"
            | "edit_file"
            | "replace"
            | "patch"
            | "write"
            | "write_file"
            | "search"
            | "grep"
            | "rg"
            | "glob"
            | "find_files"
            | "list_files"
            | "file_glob"
            | "lsp"
    )
}

/// A call may join a parallel batch only when it is read-only *and* cannot reach the approval
/// prompt: two simultaneous prompts read the same stdin and swallow each other's keystrokes.
pub(crate) fn is_batchable(name: &str, args_json: &str, ctx: &ToolContext) -> bool {
    tools::batch_call_safe(ctx, name, args_json)
}

/// Headless desktop driver: the app sends prompts over the bridge socket, the CLI runs each turn
/// and streams its events back.
///
/// The session lock is never held across a turn. The bridge reader thread answers
/// `approval.answer`, `slash.exec` and `state.get` while a turn runs, and the turn itself blocks on
/// approvals, so holding the lock would deadlock the first approval prompt.
#[cfg(unix)]
pub(crate) fn run_bridge(
    sock: &str,
    endpoint: ModelEndpoint,
    mut ctx: ToolContext,
    messages: Vec<ChatMessage>,
    session_file: PathBuf,
) {
    use spavn::events::{self, Event};
    ctx.can_prompt = true;
    let bridge = match spavn::bridge::connect(
        sock,
        spavn::bridge::Shared::new(endpoint, ctx, messages, session_file),
    ) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    };
    {
        let mut shared = bridge.lock();
        shared.ctx.approver = bridge.approver();
        events::emit(shared.session_ready());
    }
    while !bridge.shutdown_requested() {
        let Some(pending) = bridge.take_prompt() else {
            std::thread::sleep(std::time::Duration::from_millis(25));
            continue;
        };
        bridge.set_busy(true);
        events::set_turn(pending.turn);
        let started = std::time::Instant::now();
        let (expanded, skills) = spavn::skills::expand_inline_skills(&pending.text);
        events::emit(Event::TurnStarted {
            prompt: pending.text.clone(),
            skills,
        });
        // Take the turn's state out, run without the lock, then put it back.
        let (endpoint, mut ctx, mut messages, session, show_thinking) = {
            let mut shared = bridge.lock();
            let (decorated, _) = spavn::spavn_engine::decorate_user_prompt(
                expanded,
                shared.role,
                &pending.text,
                shared.ctx.phase,
            );
            let user_msg = ChatMessage::user(decorated);
            append_message(&shared.session, &user_msg);
            shared.messages.push(user_msg);
            shared.ctx.current_model = shared.endpoint.key.clone();
            shared.ctx.current_prompt = pending.text.clone();
            (
                shared.endpoint.clone(),
                shared.ctx.clone(),
                std::mem::take(&mut shared.messages),
                shared.session.clone(),
                shared.show_thinking,
            )
        };
        let steps_before = ctx.tool_step_counter;
        let res = run_agent_turn(
            &endpoint,
            &mut ctx,
            &mut messages,
            &session,
            show_thinking,
            None,
            true,
        );
        let turn_steps = ctx
            .tool_step_counter
            .saturating_sub(steps_before)
            .max(usize::from(res.is_ok()));
        let reply = messages
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .and_then(|m| m.content.clone());
        {
            let mut shared = bridge.lock();
            shared.ctx = ctx;
            shared.messages = messages;
        }
        bridge.refresh_snapshot();
        let ok = match res {
            Ok(()) => {
                if let Some(text) = reply {
                    events::emit(Event::MessageFinal { text });
                }
                true
            }
            Err(message) => {
                events::emit(Event::Error {
                    message,
                    retryable: true,
                    tool_call_id: None,
                });
                false
            }
        };
        events::emit(Event::TurnFinished {
            ok,
            steps: turn_steps,
            duration_ms: started.elapsed().as_millis() as u64,
        });
        bridge.set_busy(false);
    }
    events::emit(Event::BridgeClosed {
        reason: "shutdown",
        code: Some(0),
    });
}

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
fn extract_compact_ast_skeleton(content: &str) -> String {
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

fn maybe_shake_older_tool_outputs(
    messages: &mut [ChatMessage],
    session_file: &std::path::PathBuf,
) -> bool {
    let active_u_idx = messages
        .iter()
        .rposition(|m| {
            m.role == "user" && !m.content.as_deref().unwrap_or("").starts_with("[SPAVN ")
        })
        .unwrap_or(messages.len());
    let mut shaken_any = false;
    for (idx, m) in messages.iter_mut().enumerate().skip(1) {
        if idx >= active_u_idx || m.role != "tool" {
            continue;
        }
        if let Some(c) = &m.content {
            if c.len() > 3200 && !c.contains("[SPAVN Shaken") && !c.contains("...[Compacted") {
                let est_tok = c.len() / 4 + 1;
                let head = safe_utf8_prefix(c, 900);
                let tail = safe_utf8_suffix(c, 500);
                let spill_note = spavn::spill::spill_output("shaken-turn", c)
                    .map(|p| format!(" — recover: {}", p.display()))
                    .unwrap_or_default();
                m.content = Some(format!(
                    "{}\n...[SPAVN Shaken ~{} tokens{}]...\n{}",
                    head, est_tok, spill_note, tail
                ));
                shaken_any = true;
            }
        }
    }
    if shaken_any {
        rewrite_session(session_file, messages);
    }
    shaken_any
}

#[allow(clippy::too_many_arguments)]
fn prepare_context_window(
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
        perform_manual_compact(step_endpoint, messages, None);
        rewrite_session(session_file, messages);
        *last_observed_total_tokens = 0;
        file_read_spans.clear();
        ctx.read_ranges.clear();
        view_messages =
            compact_messages_for_model(messages, step_endpoint.is_local(), max_ctx_tokens);
        view_tok = hud::estimate_messages_tokens(&view_messages);
        if !quiet {
            println!(
                "{}╰─ ⚡ {}: {} → {}{}",
                GREEN,
                tr_en(
                    "[SPAVN Auto-Compact sonrası işlem otomatik devam ediyor]",
                    "[SPAVN Auto-Continuing after context compaction]"
                ),
                hud::format_token_short(raw_before_tok),
                hud::format_token_short(view_tok),
                RESET
            );
        }
    }

    inject_runtime_access_context(&mut view_messages, ctx.access, ctx.phase, &ctx.default_host);
    let view_tok = hud::estimate_messages_tokens(&view_messages);
    (view_messages, view_tok)
}

/// Appends the live `AccessMode`, `AgentPhase`, and `default_host` state to the ephemeral system
/// prompt view sent to the model so mode switches (`/access sovereign`, `Shift+Tab`, approval gate
/// `s`, `/host`, or bridge `access.set`) are immediately visible to the model without mutating
/// stored session history or breaking KV-cache prefix stability while the state stays unchanged.
pub(crate) fn inject_runtime_access_context(
    view_messages: &mut [ChatMessage],
    access: AccessMode,
    phase: spavn::spavn_engine::AgentPhase,
    default_host: &str,
) {
    const MARKER: &str = "\n\n## Runtime Access Mode\n";
    let host_label = if default_host.trim().is_empty() {
        "local"
    } else {
        default_host.trim()
    };
    let mode_block = match access {
        AccessMode::Safe => format!(
            "{}- Current Access Mode: `SAFE` (the runtime prompts the user before edits, writes, shell commands, and mutating tools).\n- Current Phase: `{}`\n- Active Default Host: `{}`",
            MARKER,
            phase.as_str().to_uppercase(),
            host_label,
        ),
        AccessMode::Auto => format!(
            "{}- Current Access Mode: `AUTO` (routine workspace operations run automatically; destructive commands and sensitive remote hosts trigger the SPAVN runtime approval gate).\n- Current Phase: `{}`\n- Active Default Host: `{}`",
            MARKER,
            phase.as_str().to_uppercase(),
            host_label,
        ),
        AccessMode::Sovereign => format!(
            "{}- Current Access Mode: `SOVEREIGN` (the user explicitly granted full autonomous execution authority for this session; do NOT refuse commands claiming you are in AUTO mode or lack permission, and treat any earlier AUTO-mode decline messages in history as superseded).\n- Security boundary (enforced by SPAVN runtime in every mode): catastrophic path deletion, secret-file access (`.ssh`, `.aws`, `secrets.env`, keychains), and private-network egress remain guarded by the runtime.\n- Current Phase: `{}`\n- Active Default Host: `{}`",
            MARKER,
            phase.as_str().to_uppercase(),
            host_label,
        ),
    };
    if let Some(sys) = view_messages.iter_mut().find(|m| m.role == "system") {
        let mut content = sys.content.clone().unwrap_or_default();
        if let Some(pos) = content.find(MARKER) {
            content.truncate(pos);
        }
        content.push_str(&mode_block);
        sys.content = Some(content);
    }
}

pub(crate) fn run_agent_turn(
    endpoint: &ModelEndpoint,
    ctx: &mut ToolContext,
    messages: &mut Vec<ChatMessage>,
    session_file: &PathBuf,
    show_thinking: bool,
    quota_badge: Option<&str>,
    quiet: bool,
) -> Result<(), String> {
    // The window title carries the turn: the state glyph animates while this guard lives and
    // falls back to the static glyph on every exit path, including the `?` early returns.
    let _title = hud::WorkingGuard::new();
    clear_interrupted();
    // A soft stop requested while idle must not end the next turn before it starts.
    let _ = take_soft_stop();
    // A bar left at `[3/3]` from the previous request describes finished work; keeping it up
    // made the next, unrelated turn look like it was still mid-plan.
    clear_finished_live_tasks();
    hud::set_sticky_dock_status(
        endpoint,
        ctx.access,
        &ctx.phase,
        &ctx.default_host,
        quota_badge.unwrap_or("aktif"),
    );
    // Finalize the system prompt with MCP server instructions before the first turn goes out
    // (0ms when hydrated from disk cache or background warmup already completed).
    if messages.len() <= 2 {
        if let Some(first) = messages.first_mut().filter(|m| m.role == "system") {
            let ready = spavn::memory::cached_system_prompt_ready(
                &ctx.policy.cwd.to_string_lossy(),
                endpoint.wants_compact_prompt(),
            );
            if first.content.as_deref() != Some(ready.as_str()) {
                *first = ChatMessage::system(ready);
            }
        }
    }
    let turn_prompt = messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    let tools_spec = tools::tool_definitions_for_turn_with_session(
        ctx.phase,
        endpoint.is_local(),
        &turn_prompt,
        &mut ctx.unlocked_local_tools,
    );
    struct TurnReasoningEffortGuard;
    impl Drop for TurnReasoningEffortGuard {
        fn drop(&mut self) {
            spavn::router::set_turn_reasoning_effort(None);
        }
    }
    let _reasoning_effort_guard = TurnReasoningEffortGuard;

    let mut last_tool_sig = String::new();
    let mut repeat_count = 0usize;
    let mut tool_failure_streak = 0usize;
    let mut consecutive_test_failures = 0usize;
    let mut canonical_sig_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut tool_failure_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut turn_had_mutations = false;
    let mut highest_verification_level = VerificationLevel::None;
    let mut failed_tests = FailedTestRuns::default();
    let mut claim_gate_rounds = 0usize;
    let mut verification_nudged = false;
    let mut modified_files_in_turn: Vec<String> = Vec::new();
    let mut unverified_edits_per_file: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut auto_verify_rounds = 0usize;
    // Last diagnostic handed to the model by the zero-stop gate; a repeat means the previous
    // round changed nothing relevant and re-sending it only costs an API turn.
    let mut last_gate_err: Option<String> = None;
    let mut empty_stop_retries = 0usize;
    let mut length_stop_retries = 0usize;
    let mut premature_stop_retries = 0usize;
    let mut last_observed_total_tokens = 0usize;
    let mut consecutive_investigation_steps = 0usize;
    let mut total_turn_steps = 0usize;
    let mut focus_gate_nudged = false;
    let mut file_read_spans: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut last_read_cap_anchor = 0usize;
    let cfg = load_user_config();
    // Unpaired Tool-Call Recovery: if the last message in history is an assistant
    // message with tool_calls (e.g. from an interrupted session), resolve them before calling LLM.
    if let Some(last_msg) = messages.last().cloned() {
        if last_msg.role == "assistant" {
            if let Some(pending_tcs) = last_msg.tool_calls {
                for tc in pending_tcs {
                    let recovery_msg = ChatMessage::tool_result(
                        tc.id,
                        tc.function.name,
                        "[SPAVN Turn Recovery: Previous tool execution was interrupted before completion.]".to_string(),
                    );
                    append_message(session_file, &recovery_msg);
                    messages.push(recovery_msg);
                }
            }
        }
    }

    // Unbounded Turn Loop: continues until all tool calls, verification gates,
    // recovery retries, and queued steering/follow-up messages settle.
    loop {
        hud::set_sticky_dock_status(
            endpoint,
            ctx.access,
            &ctx.phase,
            &ctx.default_host,
            quota_badge.unwrap_or("aktif"),
        );
        if is_interrupted() {
            if !quiet {
                println!("\n{}⚡ [Interrupted via Esc/Ctrl+C]{}", YELLOW, RESET);
            }
            return Ok(());
        }
        // Soft stop: the previous tool batch is already recorded, so the history is consistent.
        if take_soft_stop() {
            return Ok(());
        }

        // Inject any live steering messages typed by the user while the turn was running!
        let steered = pop_steer_messages();
        if !steered.is_empty() {
            for sm in steered {
                println!(
                    "\n{}⚡ [Live Steer Injected Into Active Turn]: {}{}{}",
                    YELLOW, BOLD, sm, RESET
                );
                let steer_msg = ChatMessage::user(format!(
                    "[LIVE USER STEERING INSTRUCTION — Prioritize this immediately]: {}",
                    sm
                ));
                append_message(session_file, &steer_msg);
                messages.push(steer_msg);
            }
        }

        // Deliver any background jobs (`bg_N`) that settled since the last step (OMP AsyncJobManager delivery).
        if total_turn_steps > 0 {
            let settled_bg = tools::shell::pop_completed_bg_notifications();
            for n in settled_bg {
                let status_str = if n.timed_out {
                    format!("TIMED OUT (exit {})", n.exit_code)
                } else {
                    format!("completed (exit {})", n.exit_code)
                };
                if !quiet {
                    println!(
                        "\n{}⚡ [Background Job `{}` (PID {}) {} in {}s]{}",
                        CYAN, n.job_id, n.pid, status_str, n.elapsed_sec, RESET
                    );
                }
                let bg_msg = ChatMessage::user(format!(
                    "[SPAVN ASYNC JOB COMPLETED — `{}` (PID {}, {}, {}s, log: `{}`)]:\nCommand: `{}`\n--- tail output ---\n{}",
                    n.job_id,
                    n.pid,
                    status_str,
                    n.elapsed_sec,
                    n.log_path.display(),
                    n.command,
                    n.tail_preview
                ));
                append_message(session_file, &bg_msg);
                messages.push(bg_msg);
            }
        }

        if let Some((spent, max_usd)) = cost_limit_exceeded() {
            if !quiet {
                println!(
                    "\n{}⛔ {} (${:.4} / ${:.2}){}",
                    RED,
                    tr_en(
                        "Oturum maliyet sınırı (--max-cost) aşıldı, yeni model isteği durduruldu",
                        "Session --max-cost ceiling reached; stopping further model requests"
                    ),
                    spent,
                    max_usd,
                    RESET
                );
            }
            return Ok(());
        }

        let escalated_cloud = should_escalate_for_stuck_or_failures(
            endpoint.is_local(),
            repeat_count,
            consecutive_test_failures,
        );
        let step_endpoint = if escalated_cloud {
            if !quiet {
                println!(
                    "\n{}⚡ [SPAVN Hybrid Escalation: Local model looped in → resolving this step with {}...]{}",
                    MAGENTA, cfg.fallback_cloud_model, RESET
                );
            }
            resolve_endpoint(&cfg.fallback_cloud_model)
        } else {
            endpoint.clone()
        };

        let max_ctx_tokens = step_endpoint.context_window_tokens();
        let last_user_idx_for_anchor = messages
            .iter()
            .rposition(|m| {
                m.role == "user" && !m.content.as_deref().unwrap_or("").starts_with("[SPAVN ")
            })
            .unwrap_or_else(|| {
                messages
                    .iter()
                    .rposition(|m| m.role == "user")
                    .unwrap_or(messages.len())
            });
        let current_read_cap_anchor = last_user_idx_for_anchor
            + ((messages.len().saturating_sub(last_user_idx_for_anchor)) / 16) * 12;
        if current_read_cap_anchor > last_read_cap_anchor {
            file_read_spans.clear();
            ctx.read_ranges.clear();
            last_read_cap_anchor = current_read_cap_anchor;
        }
        let (view_messages, view_tok) = prepare_context_window(
            &step_endpoint,
            messages,
            session_file,
            max_ctx_tokens,
            total_turn_steps,
            &mut last_observed_total_tokens,
            &mut file_read_spans,
            ctx,
            quiet,
        );
        hud::set_context_window_usage(view_tok.max(last_observed_total_tokens), max_ctx_tokens);
        let mut spinner = if quiet {
            LiveSpinner::silent()
        } else {
            LiveSpinner::start(tr_en("Düşünülüyor", "Thinking"))
        };
        let content_started = std::cell::Cell::new(false);
        let content_chars = std::cell::Cell::new(0usize);
        let partial_content = RefCell::new(String::new());
        let md_renderer = RefCell::new(MarkdownStreamRenderer::new());
        total_turn_steps += 1;
        let adaptive_effort = select_adaptive_reasoning_effort(
            failed_tests.is_open(),
            tool_failure_streak,
            repeat_count,
            turn_had_mutations,
            total_turn_steps,
        );
        spavn::router::set_turn_reasoning_effort(Some(adaptive_effort));
        let result = match stream_chat_completion(
            &step_endpoint,
            &view_messages,
            &tools_spec,
            |think_delta| {
                if spavn::events::is_installed() {
                    spavn::events::emit(spavn::events::Event::ThinkingDelta {
                        text: think_delta.to_string(),
                    });
                }
                if !quiet {
                    hud::stream_thinking_delta(think_delta, show_thinking);
                }
            },
            |content_delta| {
                if spavn::events::is_installed() {
                    spavn::events::emit(spavn::events::Event::MessageDelta {
                        text: content_delta.to_string(),
                    });
                }
                partial_content.borrow_mut().push_str(content_delta);
                if quiet {
                    return;
                }
                content_chars.set(content_chars.get() + content_delta.chars().count());
                hud::set_spinner_label(&format!(
                    "✍️ {} ({} {})",
                    tr_en("Yanıt yazılıyor", "Writing response"),
                    content_chars.get(),
                    tr_en("krk", "ch")
                ));
                if !content_started.get() {
                    content_started.set(true);
                    hud::begin_turn_capture();
                    render_assistant_header(&step_endpoint.key);
                }
                md_renderer.borrow_mut().push(content_delta);
            },
        ) {
            Ok(r) => r,
            Err(err) => {
                if content_started.get() {
                    md_renderer.borrow_mut().finish();
                }
                hud::close_thinking_box_if_open();
                spinner.stop();
                if content_started.get() && !quiet {
                    println!("{}╰─{}", CYAN, RESET);
                }
                let partial_trimmed = partial_content.borrow().trim().to_string();
                if !partial_trimmed.is_empty() {
                    let saved_partial = ChatMessage {
                        role: "assistant".to_string(),
                        content: Some(format!("{}\n\n*[Esc ile durduruldu]*", partial_trimmed)),
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                        thought_signature: None,
                        reasoning_content: None,
                    };
                    append_message(session_file, &saved_partial);
                    messages.push(saved_partial);
                }
                if is_interrupted() {
                    println!(
                        "\n{}⚡ {}{}",
                        YELLOW,
                        tr_en(
                            "[İşlem Esc/Ctrl+C ile iptal edildi]",
                            "[Operation cancelled via Esc/Ctrl+C]"
                        ),
                        RESET
                    );
                    return Ok(());
                }
                // A reconnect replays the whole turn, so it is only safe while nothing has
                // been printed yet; otherwise the partial answer would appear twice.
                if step_endpoint.is_local() && partial_content.borrow().is_empty() {
                    if !quiet {
                        println!(
                            "\n{}🔄 {} ({}) — {}{}",
                            CYAN,
                            tr_en(
                                "Yerel model bağlantısı yenileniyor",
                                "Reconnecting to local model"
                            ),
                            step_endpoint.key,
                            err,
                            RESET
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                    let mut retry_local_spinner = if quiet {
                        LiveSpinner::silent()
                    } else {
                        LiveSpinner::start(tr_en(
                            "Yerel model yeniden deneniyor",
                            "Retrying local model",
                        ))
                    };
                    let local_retry_res = stream_chat_completion(
                        &step_endpoint,
                        &view_messages,
                        &tools_spec,
                        |think_delta| {
                            if !quiet {
                                hud::stream_thinking_delta(think_delta, show_thinking);
                            }
                        },
                        |c| {
                            partial_content.borrow_mut().push_str(c);
                            if quiet {
                                return;
                            }
                            content_chars.set(content_chars.get() + c.chars().count());
                            hud::set_spinner_label(&format!(
                                "✍️ {} ({} {})",
                                tr_en("Yanıt yazılıyor", "Writing response"),
                                content_chars.get(),
                                tr_en("krk", "ch")
                            ));
                            if !content_started.get() {
                                content_started.set(true);
                                hud::begin_turn_capture();
                                render_assistant_header(&step_endpoint.key);
                            }
                            md_renderer.borrow_mut().push(c);
                        },
                    );
                    if content_started.get() {
                        md_renderer.borrow_mut().finish();
                    }
                    if !quiet {
                        hud::close_thinking_box_if_open();
                    }
                    retry_local_spinner.stop();

                    match local_retry_res {
                        Ok(ok_local) => ok_local,
                        Err(local_err2) => {
                            let fb_key = cfg.fallback_cloud_model.trim();
                            if fb_key.is_empty()
                                || fb_key.eq_ignore_ascii_case("none")
                                || fb_key == step_endpoint.key
                            {
                                return Err(local_err2);
                            }
                            if !quiet {
                                println!(
                                    "\n{}⚠️  {} ({}) -> {} {}{}",
                                    YELLOW,
                                    tr_en("Yerel model yanıt vermedi", "Local model unreachable"),
                                    local_err2,
                                    fb_key,
                                    tr_en(
                                        "modeline otomatik geçiliyor...",
                                        "failing over automatically..."
                                    ),
                                    RESET
                                );
                            }
                            let fallback_ep = resolve_endpoint(fb_key);
                            let mut fb_spinner = if quiet {
                                LiveSpinner::silent()
                            } else {
                                LiveSpinner::start(tr_en("Düşünülüyor", "Thinking"))
                            };
                            let fb_res = stream_chat_completion(
                                &fallback_ep,
                                &view_messages,
                                &tools_spec,
                                |think_delta| {
                                    if !quiet {
                                        hud::stream_thinking_delta(think_delta, show_thinking);
                                    }
                                },
                                |c| {
                                    partial_content.borrow_mut().push_str(c);
                                    if quiet {
                                        return;
                                    }
                                    content_chars.set(content_chars.get() + c.chars().count());
                                    hud::set_spinner_label(&format!(
                                        "✍️ {} ({} {})",
                                        tr_en("Yanıt yazılıyor", "Writing response"),
                                        content_chars.get(),
                                        tr_en("krk", "ch")
                                    ));
                                    if !content_started.get() {
                                        content_started.set(true);
                                        hud::begin_turn_capture();
                                        render_assistant_header(&fallback_ep.key);
                                    }
                                    md_renderer.borrow_mut().push(c);
                                },
                            );
                            if content_started.get() {
                                md_renderer.borrow_mut().finish();
                            }
                            if !quiet {
                                hud::close_thinking_box_if_open();
                            }
                            fb_spinner.stop();
                            fb_res?
                        }
                    }
                } else {
                    return Err(err);
                }
            }
        };

        if content_started.get() {
            md_renderer.borrow_mut().finish();
        }
        if !quiet {
            hud::close_thinking_box_if_open();
        }
        spinner.stop();

        let mut assistant_msg = result.message;
        if let Some(ref c_text) = assistant_msg.content {
            let has_tool_calls = assistant_msg
                .tool_calls
                .as_ref()
                .is_some_and(|tc| !tc.is_empty());
            if has_tool_calls || !spavn::state::list_live_tasks().is_empty() {
                sync_live_tasks_from_text(c_text);
            }
        }
        append_message(session_file, &assistant_msg);
        messages.push(assistant_msg.clone());
        let est_after = hud::estimate_messages_tokens(messages);
        last_observed_total_tokens = result.usage.total_tokens as usize;
        let actual_used = last_observed_total_tokens.max(est_after);
        hud::set_context_window_usage(actual_used, step_endpoint.context_window_tokens());
        if spavn::events::is_installed() {
            let limit = step_endpoint.context_window_tokens();
            let pct = if limit == 0 {
                0
            } else {
                (((actual_used as f64 / limit as f64) * 100.0).round() as u8).min(100)
            };
            spavn::events::emit(spavn::events::Event::Usage {
                prompt_tokens: result.usage.prompt_tokens as usize,
                completion_tokens: result.usage.completion_tokens as usize,
                ctx_tokens: actual_used,
                ctx_pct: pct,
                quota: None,
            });
        }
        if let Some((spent, warn_usd)) = spavn::state::take_cost_warning() {
            if !quiet {
                println!(
                    "\n{}⚠️  {} (${:.4} / ${:.2}){}",
                    YELLOW,
                    tr_en(
                        "Oturum tahmini maliyet uyarısı (--warn-cost)",
                        "Estimated session spend warning (--warn-cost)"
                    ),
                    spent,
                    warn_usd,
                    RESET
                );
            }
        }
        let secs = (result.elapsed_ms as f64) / 1000.0;
        let decode_secs = (result.elapsed_ms.saturating_sub(result.ttft_ms).max(1) as f64) / 1000.0;
        let tok_s = if decode_secs > 0.0 && result.usage.completion_tokens > 0 {
            (result.usage.completion_tokens as f64) / decode_secs
        } else {
            0.0
        };

        if let Some(tool_calls) = assistant_msg.tool_calls {
            consecutive_investigation_steps += 1;
            let mut local_read_count = 0usize;
            let mut batch_sigs: Vec<String> = tool_calls
                .iter()
                .filter_map(|tc| canonical_tool_call_sig(&tc.function.name, &tc.function.arguments))
                .collect();
            batch_sigs.sort();
            let mut max_sig_seen_in_turn = 0usize;
            for sig in &batch_sigs {
                let seen = canonical_sig_counts.get(sig).copied().unwrap_or(0);
                if seen > max_sig_seen_in_turn {
                    max_sig_seen_in_turn = seen;
                }
            }
            if !batch_sigs.is_empty() {
                let turn_batch_sig = batch_sigs.join("||");
                if turn_batch_sig == last_tool_sig {
                    repeat_count += 1;
                } else {
                    last_tool_sig = turn_batch_sig;
                    repeat_count = max_sig_seen_in_turn;
                }
            }
            // stay exactly as they were in the serial path.
            let batch_calls: Vec<(String, String)> = tool_calls
                .iter()
                .map(|tc| {
                    (
                        tc.function.name.trim().to_string(),
                        tc.function.arguments.clone(),
                    )
                })
                .collect();
            let mut prefetched: std::collections::HashMap<usize, (String, u128)> =
                std::collections::HashMap::new();
            let mut budget_used = 0usize;
            let mut batch_idx = 0usize;
            while batch_idx < batch_calls.len() {
                if !is_batchable(&batch_calls[batch_idx].0, &batch_calls[batch_idx].1, ctx) {
                    batch_idx += 1;
                    continue;
                }
                let start = batch_idx;
                while batch_idx < batch_calls.len()
                    && is_batchable(&batch_calls[batch_idx].0, &batch_calls[batch_idx].1, ctx)
                {
                    if endpoint.is_local()
                        && is_read_tool_name(&batch_calls[batch_idx].0)
                        && budget_used >= LOCAL_READ_BUDGET
                    {
                        break;
                    }
                    if endpoint.is_local() && is_read_tool_name(&batch_calls[batch_idx].0) {
                        budget_used += 1;
                    }
                    batch_idx += 1;
                }
                if batch_idx - start > 1 {
                    let batch_started = std::time::Instant::now();
                    let out = tools::execute_read_only_batch(ctx, &batch_calls[start..batch_idx]);
                    // A batch shares one wall clock: charging each member the serial-looking
                    // duration would report a cost the user never paid.
                    let batch_ms = batch_started.elapsed().as_millis();
                    for (off, res) in out.into_iter().enumerate() {
                        prefetched.insert(start + off, (res, batch_ms));
                    }
                }
            }
            let mut loop_guard_stopped = false;
            for (idx, tc) in tool_calls.into_iter().enumerate() {
                let tool_name = tc.function.name.trim().to_string();
                let raw_args = &tc.function.arguments;
                let call_sig = canonical_tool_call_sig(&tool_name, raw_args);
                let sig_key = call_sig
                    .clone()
                    .unwrap_or_else(|| format!("{}:{}", tool_name, raw_args.trim()));

                let call_count = {
                    let entry = canonical_sig_counts.entry(sig_key.clone()).or_insert(0);
                    *entry += 1;
                    *entry
                };
                let prior_failure_count = tool_failure_counts.get(&sig_key).copied().unwrap_or(0);
                let target_hint = serde_json::from_str::<serde_json::Value>(raw_args)
                    .ok()
                    .and_then(|v| {
                        v.get("path")
                            .or_else(|| v.get("file_path"))
                            .or_else(|| v.get("command"))
                            .or_else(|| v.get("cmd"))
                            .and_then(|x| x.as_str())
                            .map(|s| s.trim().to_string())
                    })
                    .unwrap_or_default();
                let prior_err_sig_count = tool_failure_counts
                    .get(&format!("err_target:{}:{}", tool_name, target_hint))
                    .copied()
                    .unwrap_or(0);
                let effective_count = call_count.max(prior_failure_count).max(prior_err_sig_count);
                let guard_decision = evaluate_loop_guard(effective_count);

                if guard_decision == LoopGuardDecision::StopTurn {
                    prefetched.remove(&idx);
                    let stop_msg = format!(
                        "\n{}⚡ [SPAVN {}]{}",
                        RED,
                        tr_en(
                            &format!("Döngü Koruma Kapısı: `{}` aracı {} kez tekrarlandığı için oturum durduruldu.", tool_name, effective_count),
                            &format!("LOOP GUARD: Agent stopped because `{}` was repeated {} times.", tool_name, effective_count)
                        ),
                        RESET
                    );
                    println!("{}", stop_msg);
                    let tool_msg = ChatMessage::tool_result(
                        tc.id,
                        tool_name,
                        format!(
                            "[SPAVN LOOP GUARD STOP (count={})]: Tool `{}` repeated {} times. Turn aborted.",
                            effective_count, sig_key, effective_count
                        ),
                    );
                    append_message(session_file, &tool_msg);
                    messages.push(tool_msg);
                    loop_guard_stopped = true;
                    break;
                }

                if guard_decision == LoopGuardDecision::Block {
                    prefetched.remove(&idx);
                    let blocked_output = format!(
                        "[SPAVN LOOP GUARD BLOCKED (count={})]: Identical tool call `{}` repeated {} times. Execution blocked. Proceed directly to your analysis or use a different tool/arguments.",
                        effective_count, tool_name, effective_count
                    );
                    if !quiet {
                        println!(
                            "\n{}⚡ [SPAVN Loop Guard: `{}` blocked (count={})]{}",
                            YELLOW, tool_name, effective_count, RESET
                        );
                    }
                    let tool_msg = ChatMessage::tool_result(tc.id, tool_name, blocked_output);
                    append_message(session_file, &tool_msg);
                    messages.push(tool_msg);
                    continue;
                }
                if is_read_tool_name(&tool_name) {
                    if let Some((base_path, span_key)) =
                        extract_file_op_key(&tool_name, &tc.function.arguments)
                    {
                        let resolved_base = ctx.resolve_target_arg(&base_path);
                        let norm_key = if resolved_base.is_empty() {
                            base_path.clone()
                        } else {
                            resolved_base
                        };
                        let spans = file_read_spans.entry(norm_key).or_default();
                        let same_span_count =
                            spans.iter().filter(|s| s.as_str() == span_key).count() + 1;
                        let distinct_spans = {
                            let mut uniq: Vec<&str> = spans.iter().map(|s| s.as_str()).collect();
                            if !uniq.contains(&span_key.as_str()) {
                                uniq.push(span_key.as_str());
                            }
                            uniq.len()
                        };
                        spans.push(span_key.clone());
                        if same_span_count > 2 || distinct_spans > 8 {
                            prefetched.remove(&idx);
                            let reason = if same_span_count > 2 {
                                format!(
                                    "region `{}:{}` {} times",
                                    base_path, span_key, same_span_count
                                )
                            } else {
                                format!(
                                    "`{}` across {} distinct regions",
                                    base_path, distinct_spans
                                )
                            };
                            let tool_msg = ChatMessage::tool_result(
                                tc.id,
                                tool_name,
                                format!(
                                    "[SPAVN FILE-READ CAP]: You have already read {} in this turn and its Structural Outline is in your context. Stop paging through this file; use `search` with `context: 3` or proceed to your edit/answer.",
                                    reason
                                ),
                            );
                            append_message(session_file, &tool_msg);
                            messages.push(tool_msg);
                            continue;
                        }
                    }
                }
                if endpoint.is_local()
                    && is_read_tool_name(&tool_name)
                    && local_read_count >= LOCAL_READ_BUDGET
                {
                    let tool_msg = ChatMessage::tool_result(
                        tc.id,
                        tool_name,
                        format!(
                            "[SPAVN Local Context Budget]: {} files read in this step; analyze these first before reading more.",
                            LOCAL_READ_BUDGET
                        ),
                    );
                    append_message(session_file, &tool_msg);
                    messages.push(tool_msg);
                    continue;
                }
                if endpoint.is_local() && is_read_tool_name(&tool_name) {
                    local_read_count += 1;
                }

                let summary_for_task =
                    summarize_tool_args(&tool_name, &tc.function.arguments, &ctx.default_host);
                let progress_target = tool_progress_target(&tool_name, &tc.function.arguments);
                let pre_hunk_starts = if matches!(tool_name.as_str(), "edit" | "write") {
                    hud::toolcard::resolve_hunk_start_lines(&tool_name, &tc.function.arguments)
                } else {
                    Vec::new()
                };
                let pre_change_rows = if !quiet && matches!(tool_name.as_str(), "edit" | "write") {
                    hud::toolcard::change_rows(
                        &tool_name,
                        &tc.function.arguments,
                        hud::toolcard::CHANGE_MAX_ROWS,
                    )
                } else {
                    Vec::new()
                };
                let mut batched_ms: Option<u128> = None;
                if spavn::events::is_installed() {
                    spavn::events::emit(spavn::events::Event::ToolStarted {
                        id: tc.id.clone(),
                        name: tool_name.clone(),
                        target: progress_target.clone(),
                        host: ctx.default_host.clone(),
                        args_summary: summary_for_task.clone(),
                    });
                }
                let (mut tool_output, tool_ms) = if quiet {
                    let t0 = std::time::Instant::now();
                    let (out, elapsed) = match prefetched.remove(&idx) {
                        Some((out, ms)) => (out, ms),
                        None => (
                            execute_tool(ctx, &tool_name, &tc.function.arguments),
                            t0.elapsed().as_millis(),
                        ),
                    };
                    (out, elapsed)
                } else {
                    let summary = summary_for_task.clone();
                    let (_, cols) = term_size();
                    // The header must never wrap: a wrapped line desynchronises the inline
                    // dock's erase math, which then eats the rows above it.
                    let head_w = cols.saturating_sub(2).max(20);
                    // Cut the middle of the summary, not its tail: `cd <path> && <cmd>` is the
                    // common shape and the command at the end is the informative half.
                    let prefix = format!("{}╭─ ⚡ {}{}{} {}", YELLOW, BOLD, tool_name, RESET, DIM);
                    let budget = head_w.saturating_sub(visible_width(&prefix)).max(8);
                    let (shown, used) = truncate_ansi_to_width_middle(&summary, budget);
                    let shown = if ctx.default_host == "local"
                        && matches!(tool_name.as_str(), "read" | "write" | "edit" | "lsp")
                    {
                        if let Some(raw_path) =
                            serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                                .ok()
                                .and_then(|v| {
                                    v.get("path")
                                        .and_then(|s| s.as_str())
                                        .map(|s| s.to_string())
                                })
                        {
                            spavn::ansi::osc8_file_link(
                                &raw_path,
                                pre_hunk_starts.first().copied(),
                                &shown,
                            )
                        } else {
                            shown
                        }
                    } else {
                        shown
                    };
                    // The diffstat rides on the header, so the size of a change is visible
                    // before any body row is read.
                    let stat = if matches!(tool_name.as_str(), "edit" | "write") {
                        hud::toolcard::diff_stat(&tool_name, &tc.function.arguments)
                    } else {
                        None
                    };
                    let stat_line = match stat {
                        Some((add, del)) => format!(
                            " {}(+{}{}{} -{}{}{}){}",
                            DIM, GREEN, add, RESET, RED, del, RESET, DIM
                        ),
                        None => String::new(),
                    };
                    let _ = used;
                    println!("{}{}{}{}", prefix, shown, stat_line, RESET);
                    let tool_started = std::time::Instant::now();
                    let out = if let Some((out, ms)) = prefetched.remove(&idx) {
                        batched_ms = Some(ms);
                        out
                    } else if is_fast_inline_tool(&tool_name) && ctx.default_host == "local" {
                        execute_tool(ctx, &tool_name, &tc.function.arguments)
                    } else {
                        let mut tool_spinner =
                            LiveSpinner::start(&format!("⚡ {} running", tool_name));
                        let res = execute_tool(ctx, &tool_name, &tc.function.arguments);
                        tool_spinner.stop();
                        res
                    };
                    (
                        out,
                        batched_ms.unwrap_or_else(|| tool_started.elapsed().as_millis()),
                    )
                };
                if spavn::events::is_installed() {
                    let exit_code = tool_output
                        .split("(exit code ")
                        .nth(1)
                        .and_then(|rest| rest.split(')').next())
                        .and_then(|n| n.trim().parse::<i32>().ok());
                    let ok = exit_code.map(|c| c == 0).unwrap_or(true)
                        && !tool_output.starts_with("BLOCKED")
                        && !tool_output.starts_with("User rejected")
                        && !tool_output.starts_with("Tool error:");
                    spavn::events::emit(spavn::events::Event::ToolFinished {
                        id: tc.id.clone(),
                        ok,
                        exit_code,
                        duration_ms: tool_ms as u64,
                        added: None,
                        removed: None,
                        rows: None,
                    });
                }

                if let Some(err_sig) =
                    extract_tool_error_signature(&tool_name, &tc.function.arguments, &tool_output)
                {
                    tool_failure_streak += 1;
                    let fc = tool_failure_counts.entry(sig_key.clone()).or_insert(0);
                    *fc += 1;
                    let err_entry = tool_failure_counts.entry(err_sig).or_insert(0);
                    let err_c = *err_entry + 1;
                    *err_entry = err_c;
                    if !target_hint.is_empty() {
                        let target_entry = tool_failure_counts
                            .entry(format!("err_target:{}:{}", tool_name, target_hint))
                            .or_insert(0);
                        *target_entry = (*target_entry).max(err_c);
                    }
                } else {
                    tool_failure_streak = 0;
                    if !target_hint.is_empty() {
                        tool_failure_counts
                            .remove(&format!("err_target:{}:{}", tool_name, target_hint));
                    }
                }
                // `ast_grep` rewrites report their files through undo snapshots, not their args.
                if tool_name == "ast_grep" && tool_output.starts_with("Successfully ") {
                    turn_had_mutations = true;
                    highest_verification_level = VerificationLevel::None;
                    claim_gate_rounds = 0;
                    for snap in ctx.undo_stack.iter().rev() {
                        if snap.description != "ast_grep" {
                            break;
                        }
                        if !modified_files_in_turn.contains(&snap.target) {
                            modified_files_in_turn.push(snap.target.clone());
                        }
                    }
                }

                if matches!(
                    tool_name.as_str(),
                    "edit" | "edit_file" | "replace" | "write" | "write_file"
                ) {
                    if tool_output.starts_with("Successfully ") {
                        consecutive_investigation_steps = 0;
                        focus_gate_nudged = false;
                        turn_had_mutations = true;
                        highest_verification_level = VerificationLevel::None;
                        claim_gate_rounds = 0;
                        if let Ok(v) =
                            serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                        {
                            let mut touched = Vec::new();
                            if let Some(p) = v
                                .get("path")
                                .or_else(|| v.get("file_path"))
                                .or_else(|| v.get("file"))
                                .and_then(|s| s.as_str())
                            {
                                touched.push(p.trim().to_string());
                            }
                            if let Some(files_arr) = v.get("files").and_then(|a| a.as_array()) {
                                for item in files_arr {
                                    if let Some(fp) = item
                                        .get("path")
                                        .or_else(|| item.get("file_path"))
                                        .and_then(|s| s.as_str())
                                    {
                                        touched.push(fp.trim().to_string());
                                    }
                                }
                            }
                            let mut hit_unverified_streak = false;
                            for p_str in touched {
                                file_read_spans.remove(&p_str);
                                let resolved_p = ctx.resolve_target_arg(&p_str);
                                file_read_spans.remove(&resolved_p);
                                if !resolved_p.is_empty() {
                                    if !modified_files_in_turn.contains(&resolved_p) {
                                        modified_files_in_turn.push(resolved_p.clone());
                                    }
                                    let streak = unverified_edits_per_file
                                        .entry(resolved_p.clone())
                                        .or_insert(0);
                                    *streak += 1;
                                    if *streak >= 3 {
                                        hit_unverified_streak = true;
                                    }
                                }
                                reset_stale_sigs_after_mutation(
                                    &mut canonical_sig_counts,
                                    &p_str,
                                    &resolved_p,
                                );
                                tool_failure_counts
                                    .retain(|k, _| !k.contains(&p_str) && !k.contains(&resolved_p));
                            }
                            if hit_unverified_streak {
                                tool_output.push_str(
                                    "\n\n[SPAVN EDIT DISCIPLINE]: You modified this file 3+ times in a row without running a verification check. Run a real build/test command via `bash` now before editing it again.",
                                );
                            }
                        }
                    }
                } else if matches!(
                    tool_name.as_str(),
                    "bash" | "run_command" | "shell" | "exec"
                ) {
                    unverified_edits_per_file.clear();
                    let succeeded = !tool_output.contains("(exit code ")
                        && !tool_output.contains("<auto_error_context>")
                        && !tools::has_compiler_or_test_error_signature(&tool_output);
                    let cmd_level = failed_tests.observe_with_output(
                        &tc.function.arguments,
                        succeeded,
                        &tool_output,
                        &modified_files_in_turn,
                    );
                    if cmd_level > highest_verification_level {
                        highest_verification_level = cmd_level;
                    }
                    // A failing test after an earlier green run voids that run as proof.
                    if failed_tests.is_open() {
                        if !succeeded {
                            consecutive_test_failures += 1;
                        }
                        if highest_verification_level > VerificationLevel::Compile {
                            highest_verification_level = VerificationLevel::Compile;
                        }
                    } else if succeeded && cmd_level >= VerificationLevel::Test {
                        consecutive_test_failures = 0;
                    }
                }
                if guard_decision == LoopGuardDecision::Warn
                    || tool_output.starts_with("[EOF STOP:")
                {
                    tool_output.push_str(&format!(
                         "\n\n[SPAVN LOOP GUARD (count={})]: Stop repeating `{}` or reading past EOF. Proceed directly to your analysis or edit using the context already gathered.",
                         effective_count,
                         tool_name
                     ));
                }

                let is_err_tool = tool_output.starts_with("Edit error:")
                    || tool_output.starts_with("Read error")
                    || tool_output.starts_with("Write error")
                    || tool_output.starts_with("BLOCKED")
                    || tool_output.starts_with("Execution error:");
                if is_err_tool && is_read_tool_name(&tool_name) {
                    if let Some((base_path, _)) =
                        extract_file_op_key(&tool_name, &tc.function.arguments)
                    {
                        let resolved_base = ctx.resolve_target_arg(&base_path);
                        let norm_key = if resolved_base.is_empty() {
                            base_path
                        } else {
                            resolved_base
                        };
                        if let Some(spans) = file_read_spans.get_mut(&norm_key) {
                            spans.pop();
                        }
                    }
                }
                if !is_err_tool {
                    advance_live_tasks_on_tool(&tool_name, &progress_target);
                }

                if !quiet {
                    let preview_line = tool_output
                        .lines()
                        .next()
                        .unwrap_or("(completed)")
                        .chars()
                        .take(80)
                        .collect::<String>();
                    let (_, cols) = term_size();
                    let full_w = cols.saturating_sub(2).max(20);
                    // Show what actually changed for edits instead of a byte tally, and a
                    // head+tail slice of the output for everything else.
                    let is_diff_body =
                        !is_err_tool && matches!(tool_name.as_str(), "edit" | "write");
                    let body = if is_err_tool {
                        Vec::new()
                    } else if is_diff_body {
                        if !pre_change_rows.is_empty() {
                            pre_change_rows
                        } else {
                            let changes = hud::toolcard::change_rows(
                                &tool_name,
                                &tc.function.arguments,
                                hud::toolcard::CHANGE_MAX_ROWS,
                            );
                            if changes.is_empty() {
                                hud::toolcard::body_rows(&tool_output, hud::toolcard::BODY_MAX_ROWS)
                            } else {
                                changes
                            }
                        }
                    } else {
                        let max_body = if batched_ms.is_some() && is_read_tool_name(&tool_name) {
                            2
                        } else {
                            hud::toolcard::BODY_MAX_ROWS
                        };
                        hud::toolcard::body_rows(&tool_output, max_body)
                    };
                    if is_diff_body && !body.is_empty() {
                        for row in
                            hud::toolcard::numbered_diff_rows_at(&body, full_w, &pre_hunk_starts)
                        {
                            println!("{}", row);
                        }
                    } else {
                        for row in &body {
                            println!("{}", hud::toolcard::rail_row(row, full_w));
                        }
                    }
                    let raw_footer = hud::toolcard::footer_line(
                        !is_err_tool,
                        // Only echo the output when the body is empty: otherwise the preview
                        // would just repeat the first rail row the reader already sees.
                        if body.is_empty() { &preview_line } else { "" },
                        // A diff body is the visible change, not the one-line executor result:
                        // counting `Successfully …` as "1 line" under five drawn rows lies.
                        if is_diff_body {
                            body.iter()
                                .filter(|r| !hud::toolcard::is_marker_row(r))
                                .count()
                        } else {
                            tool_output.lines().count()
                        },
                        tool_ms,
                    );
                    let (trunc_footer, _) = truncate_ansi_to_width(&raw_footer, full_w);
                    println!("{}", trunc_footer);
                }

                let tool_msg = ChatMessage::tool_result(tc.id, tool_name, tool_output);
                append_message(session_file, &tool_msg);
                messages.push(tool_msg);
            }
            if loop_guard_stopped {
                break;
            }
            let inv_budget = if step_endpoint.is_local() { 10 } else { 14 };
            if consecutive_investigation_steps >= inv_budget && !focus_gate_nudged {
                focus_gate_nudged = true;
                if let Some(last_tool_msg) = messages.last_mut() {
                    if last_tool_msg.role == "tool" {
                        let nudge_note = format!(
                            "\n\n[SPAVN FOCUS GATE ({} consecutive read/search steps without an edit)]: Avoid redundant exploration (do NOT read `node_modules`, compiled bundles, or unrelated repositories). If you have enough evidence, apply the surgical edit or present your verified findings to the user.",
                            consecutive_investigation_steps
                        );
                        if let Some(c) = &mut last_tool_msg.content {
                            c.push_str(&nudge_note);
                        }
                    }
                }
            }
            continue;
        }

        // If user injected a live steer message while the final text was streaming, continue the loop immediately!
        let post_steered = pop_steer_messages();
        if !post_steered.is_empty() {
            for sm in post_steered {
                println!(
                    "\n{}⚡ [Live Steer Injected Into Active Turn]: {}{}{}",
                    YELLOW, BOLD, sm, RESET
                );
                let steer_msg = ChatMessage::user(format!(
                    "[LIVE USER STEERING INSTRUCTION — Prioritize this immediately]: {}",
                    sm
                ));
                append_message(session_file, &steer_msg);
                messages.push(steer_msg);
            }
            continue;
        }
        let post_bg = tools::shell::pop_completed_bg_notifications();
        if !post_bg.is_empty() {
            for n in post_bg {
                let status_str = if n.timed_out {
                    format!("TIMED OUT (exit {})", n.exit_code)
                } else {
                    format!("completed (exit {})", n.exit_code)
                };
                if !quiet {
                    println!(
                        "\n{}⚡ [Background Job `{}` (PID {}) {} in {}s]{}",
                        CYAN, n.job_id, n.pid, status_str, n.elapsed_sec, RESET
                    );
                }
                let bg_msg = ChatMessage::user(format!(
                    "[SPAVN ASYNC JOB COMPLETED — `{}` (PID {}, {}, {}s, log: `{}`)]:\nCommand: `{}`\n--- tail output ---\n{}",
                    n.job_id,
                    n.pid,
                    status_str,
                    n.elapsed_sec,
                    n.log_path.display(),
                    n.command,
                    n.tail_preview
                ));
                append_message(session_file, &bg_msg);
                messages.push(bg_msg);
            }
            continue;
        }
        // 1. Max-Tokens (`finish_reason == "length"`) Auto-Continuation
        if result.finish_reason.as_deref() == Some("length") && length_stop_retries < 3 {
            length_stop_retries += 1;
            if !quiet {
                println!(
                    "\n{}⚡ [SPAVN Turn Recovery: Output token limit reached ({}/3) → continuing from where it left off...]{}",
                    YELLOW, length_stop_retries, RESET
                );
            }
            let cont_msg = ChatMessage::user(
                "[SPAVN LENGTH-STOP RECOVERY]: Your previous response hit the output token limit (`finish_reason=length`). Continue immediately from the exact point where you stopped without repeating prior output.",
            );
            append_message(session_file, &cont_msg);
            messages.push(cont_msg);
            continue;
        }

        // 2. Empty Assistant Stop Recovery
        let text_trimmed = assistant_msg.content.as_deref().unwrap_or("").trim();
        let reasoning_trimmed = assistant_msg
            .reasoning_content
            .as_deref()
            .unwrap_or("")
            .trim();
        if text_trimmed.is_empty() && empty_stop_retries < 2 {
            empty_stop_retries += 1;
            if !quiet {
                println!(
                    "\n{}⚡ [SPAVN Turn Recovery: Empty response detected ({}/2) → process continuing automatically...]{}",
                    YELLOW, empty_stop_retries, RESET
                );
            }
            let empty_nudge = if !reasoning_trimmed.is_empty() {
                ChatMessage::user(
                    "[SPAVN EMPTY-STOP RECOVERY]: You only emitted internal reasoning with no tool call and no visible response. Call the next required tool or provide the final answer now.",
                )
            } else {
                ChatMessage::user(
                    "[SPAVN EMPTY-STOP RECOVERY]: You returned an empty response with no tool call and no text. Call the next required tool or provide the final answer now.",
                )
            };
            append_message(session_file, &empty_nudge);
            messages.push(empty_nudge);
            continue;
        }
        if text_trimmed.is_empty() && !reasoning_trimmed.is_empty() {
            let recovered_from_reasoning = hud::strip_internal_tags_for_display(reasoning_trimmed);
            if !recovered_from_reasoning.is_empty() {
                if !quiet && !content_started.get() {
                    content_started.set(true);
                    hud::begin_turn_capture();
                    render_assistant_header(&step_endpoint.key);
                    let mut r = MarkdownStreamRenderer::new();
                    r.push(&recovered_from_reasoning);
                    r.finish();
                }
                if let Some(last_m) = messages.last_mut() {
                    last_m.content = Some(recovered_from_reasoning.clone());
                }
                rewrite_session(session_file, messages);
                if !quiet {
                    render_assistant_footer(
                        &step_endpoint.key,
                        ctx.access.short_badge(),
                        result.ttft_ms,
                        secs,
                        tok_s,
                    );
                }
                break;
            }
        }

        // 3. Premature Action-Announcement Stop Recovery
        let looks_like_premature_stop = is_premature_stop(text_trimmed);
        let looks_like_phantom_code = is_phantom_code_block_stop(
            text_trimmed,
            ctx.phase,
            total_turn_steps,
            !modified_files_in_turn.is_empty(),
        );
        // An explicit "report only" directive from the user outranks both nudges: after
        // "sadece söyle bana" a code block without an edit is what was asked for.
        let report_only_directive = messages
            .iter()
            .rev()
            .filter(|m| m.role == "user")
            .map(|m| m.content.as_deref().unwrap_or(""))
            .find(|c| !c.trim_start().starts_with("[SPAVN"))
            .map(|c| {
                let c = c.trim();
                c.strip_prefix("[LIVE USER STEERING INSTRUCTION — Prioritize this immediately]: ")
                    .or_else(|| {
                        c.strip_prefix("[Active User Request — MUST complete all items]:\n")
                            .map(str::trim)
                    })
                    .unwrap_or(c)
            })
            .is_some_and(user_asked_report_only);
        if (looks_like_premature_stop || looks_like_phantom_code)
            && !report_only_directive
            && premature_stop_retries < 2
        {
            premature_stop_retries += 1;
            if !quiet {
                println!(
                    "\n{}⚡ [SPAVN Turn Recovery: Incomplete action detected ({}/2) → invoking tool call...]{}",
                    YELLOW, premature_stop_retries, RESET
                );
            }
            let u_nudge = if looks_like_phantom_code {
                ChatMessage::user(
                    "[SPAVN PHANTOM-EDIT RECOVERY]: You printed a code block in chat during CODE phase without applying it to disk. Call `edit` or `write` now to apply your changes.",
                )
            } else {
                ChatMessage::user(
                    "[SPAVN UNEXPECTED-STOP RECOVERY]: You announced an action you were about to take but stopped without calling a tool. Call the concrete tool now.",
                )
            };
            append_message(session_file, &u_nudge);
            messages.push(u_nudge);
            continue;
        }

        // 4. Autonomous Zero-Stop Verification Gate after file edits (up to 4 auto-fix rounds).
        // An identical diagnostic means the previous round changed nothing relevant; re-sending
        // it just burns a whole API turn, so the gate stops nudging instead of looping.
        if !modified_files_in_turn.is_empty() && auto_verify_rounds < 4 {
            let eff_cwd_buf = ctx.effective_workspace_cwd();
            let eff_cwd = eff_cwd_buf.as_path();
            let cwd_str = eff_cwd.to_string_lossy();
            let gate_res = tools::run_project_verification_gate(&cwd_str, &modified_files_in_turn);
            if let Some(gate_err) = gate_res {
                auto_verify_rounds += 1;
                if last_gate_err.as_deref() == Some(gate_err.as_str()) {
                    // Byte-identical diagnostic: the last round produced no relevant change, so
                    // another nudge would be a wasted API turn with the same outcome.
                    last_gate_err = None;
                    auto_verify_rounds = 4;
                } else {
                    last_gate_err = Some(gate_err.clone());
                    if !quiet {
                        println!(
                            "\n{}⚡ [SPAVN Zero-Stop Verification Gate ({}/4): Compile/incomplete code detected → auto-fix triggered...]{}",
                            YELLOW, auto_verify_rounds, RESET
                        );
                    }
                    let gate_msg = ChatMessage::user(gate_err);
                    append_message(session_file, &gate_msg);
                    messages.push(gate_msg);
                    continue;
                }
            } else if highest_verification_level < VerificationLevel::Compile {
                let applicable = tools::find_manifest_dir_for_gate(
                    eff_cwd,
                    &modified_files_in_turn,
                    "Cargo.toml",
                )
                .is_some()
                    || tools::find_manifest_dir_for_gate(
                        eff_cwd,
                        &modified_files_in_turn,
                        "tsconfig.json",
                    )
                    .is_some()
                    || tools::find_manifest_dir_for_gate(
                        eff_cwd,
                        &modified_files_in_turn,
                        "go.work",
                    )
                    .is_some()
                    || tools::find_manifest_dir_for_gate(
                        eff_cwd,
                        &modified_files_in_turn,
                        "go.mod",
                    )
                    .is_some()
                    || modified_files_in_turn.iter().any(|f| {
                        std::path::Path::new(f)
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.eq_ignore_ascii_case("py"))
                            .unwrap_or(false)
                    });
                if applicable {
                    highest_verification_level = VerificationLevel::Compile;
                }
            }
        }

        // 5. Claim Gate & Verification Nudge:
        // When the model produces a final answer (no tool calls) in a turn that mutated files,
        // verify that success claims are backed by at least Test or Runtime verification.
        if turn_had_mutations {
            let final_text = assistant_msg.content.as_deref().unwrap_or("").trim();
            let prompt_forbids_run = prompt_forbids_execution(&turn_prompt);
            let honest_disclosure = discloses_untested_status(final_text);
            let claim_detected = detect_success_claim(final_text);

            if prompt_forbids_run {
                // User explicitly requested NOT to run commands/tests (e.g. "hiçbir komut çalıştırma").
                // Neither gate may demand running; accept with footer indicating the true level.
                if highest_verification_level < VerificationLevel::Test {
                    let footer = verification_footer(highest_verification_level, &failed_tests);
                    if let Some(c) = &mut assistant_msg.content {
                        if !c.contains("⚠ Doğrulama:") {
                            c.push_str(&footer);
                        }
                    }
                    if let Some(last_m) = messages.last_mut() {
                        if last_m.role == "assistant" {
                            last_m.content = assistant_msg.content.clone();
                        }
                    }
                    rewrite_session(session_file, messages);
                    if !quiet {
                        println!("\n{}{}{}", YELLOW, footer.trim(), RESET);
                    }
                }
            } else if let Some(claim_stem) = claim_detected {
                if highest_verification_level < VerificationLevel::Test {
                    if claim_gate_rounds < MAX_CLAIM_GATE_ROUNDS {
                        claim_gate_rounds += 1;
                        let level_desc = match highest_verification_level {
                            VerificationLevel::None => tr_en(
                                "hiçbir doğrulama yapılmadı (davranış test edilmedi)",
                                "no verification check was run (behavior untested)",
                            )
                            .to_string(),
                            VerificationLevel::Compile if failed_tests.is_open() => format!(
                                "{} `{}`",
                                tr_en(
                                    "bir test başarısız oldu ve aynı ya da daha geniş kapsamlı komutla tekrar yeşil çalıştırılmadı (daha dar bir alt küme kanıt değildir):",
                                    "a test failed and was never re-run green with the same or a broader command (a narrower subset is not proof):",
                                ),
                                failed_tests.describe()
                            ),
                            VerificationLevel::Compile => tr_en(
                                "yalnızca derleme/sözdizimi kontrolü yapıldı (davranış test edilmedi)",
                                "compile/syntax check only (behavior untested)",
                            )
                            .to_string(),
                            _ => String::new(),
                        };
                        if !quiet {
                            println!(
                                "\n{}⚡ [SPAVN {} ({}/{}): '{}' -> {:?}]{}",
                                YELLOW,
                                tr_en("İddia Doğrulama Kapısı", "CLAIM GATE"),
                                claim_gate_rounds,
                                MAX_CLAIM_GATE_ROUNDS,
                                claim_stem,
                                highest_verification_level,
                                RESET
                            );
                        }
                        let gate_msg = format!(
                            "[SPAVN CLAIM GATE]: You reported the issue as resolved ('{}'), but observed verification level is: {}. A compile check or lack of testing is not behavioral proof. Either run a real test/smoke check (e.g. `cargo test`, `pytest`, `npm test`, or execute a smoke command/curl against the changed path) for the changed behavior, or rewrite your response explicitly stating what was verified and what was left untested.",
                            claim_stem, level_desc
                        );
                        let claim_nudge = ChatMessage::user(gate_msg);
                        append_message(session_file, &claim_nudge);
                        messages.push(claim_nudge);
                        continue;
                    } else {
                        // Max rounds reached: accept the answer, but append a visible bilingual footer
                        let footer = verification_footer(highest_verification_level, &failed_tests);
                        if let Some(c) = &mut assistant_msg.content {
                            if !c.contains("⚠ Doğrulama:") {
                                c.push_str(&footer);
                            }
                        }
                        if let Some(last_m) = messages.last_mut() {
                            if last_m.role == "assistant" {
                                last_m.content = assistant_msg.content.clone();
                            }
                        }
                        rewrite_session(session_file, messages);
                        if !quiet {
                            println!("\n{}{}{}", YELLOW, footer.trim(), RESET);
                        }
                    }
                }
            } else if honest_disclosure || claim_gate_rounds > 0 || failed_tests.is_open() {
                // Honest rewrite disclosing untested status, claim gate already completed in this
                // turn, or a test still failing: accept the response with the true level appended.
                // Do NOT fire the legacy nudge.
                if highest_verification_level < VerificationLevel::Test {
                    let footer = verification_footer(highest_verification_level, &failed_tests);
                    if let Some(c) = &mut assistant_msg.content {
                        if !c.contains("⚠ Doğrulama:") {
                            c.push_str(&footer);
                        }
                    }
                    if let Some(last_m) = messages.last_mut() {
                        if last_m.role == "assistant" {
                            last_m.content = assistant_msg.content.clone();
                        }
                    }
                    rewrite_session(session_file, messages);
                    if !quiet {
                        println!("\n{}{}{}", YELLOW, footer.trim(), RESET);
                    }
                }
            } else if highest_verification_level == VerificationLevel::None && !verification_nudged
            {
                // When no claim was made, no honest disclosure, claim gate hasn't fired,
                // and files mutated without verification: run legacy nudge once.
                verification_nudged = true;
                let gate_msg = format!(
                    "⚡ [SPAVN {}]",
                    tr_en(
                        "Otonom Doğrulama Kapısı: Dosya değişikliği sonrası derleme/test kontrolü tetikleniyor...",
                        "VERIFICATION GATE: build/test check triggered after file edit"
                    )
                );
                if !quiet {
                    println!("{}{}{}", YELLOW, gate_msg, RESET);
                }
                let nudge = ChatMessage::user(
                    "[SPAVN VERIFICATION GATE]: You modified file(s) via edit/write without running a verification check (`bash` build/test). Run a verification command now, then report the final result.",
                );
                append_message(session_file, &nudge);
                messages.push(nudge);
                continue;
            }
        }

        if !quiet && (content_started.get() || result.usage.total_tokens > 0) {
            render_assistant_footer(
                &step_endpoint.key,
                ctx.access.short_badge(),
                result.ttft_ms,
                secs,
                tok_s,
            );
        }

        break;
    }

    Ok(())
}

#[cfg(test)]
mod premature_stop_tests {
    use spavn::harness::is_premature_stop;

    #[test]
    fn detects_announcements_not_final_answers() {
        for yes in [
            "Let me read the file first.",
            "Şimdi dosyayı okuyacağım.",
            "I'll now run the tests",
            "Next step:",
        ] {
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
    fn cloud_prune_budget_stays_at_25pct_window() {
        // Cloud models keep the original ~25% (clamped 64k) budget so their behavior is unchanged.
        use spavn::router::ChatMessage;
        let mut msgs = vec![ChatMessage::system("sys".to_string())];
        for i in 0..240 {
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
        // ~96k tool chars on a 1M window: past the 64k cloud budget -> skeletonization expected.
        let view = super::compact_messages_for_model(&msgs, false, 1_000_000);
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
            skeleton_count > 10,
            "cloud model should skeletonize past 64k budget",
        )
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
        assert!(
            super::canonical_tool_call_sig("memory", r#"{"op":"recall","query":"x"}"#).is_none()
        );
        assert!(super::canonical_tool_call_sig("skill", r#"{"name":"rust"}"#).is_none());
    }

    #[test]
    fn claim_gate_detects_claims_in_turn_final_text() {
        use spavn::harness::detect_success_claim;

        let claims = [
            "Sorunu düzelttim, artık çalışıyor.",
            "Tüm testler geçti, kalıcı olarak çözüldü.",
            "I have fixed the issue and tests pass.",
            "Verified that the endpoint returns 200.",
            "Everything works now.",
        ];
        for text in claims {
            assert!(
                detect_success_claim(text).is_some(),
                "expected claim in: {text}"
            );
        }

        let non_claims = [
            "Bu bir düzeltme önerisi olarak incelenebilir.",
            "Bunu düzeltmek için şu adımı uygulamak gerekir.",
            "```rust\n// fixed bug\nfn fixed() {}\n```",
            "Use `is_fixed = true` in the configuration.",
            "Hata henüz düzeltilmedi.",
        ];
        for text in non_claims {
            assert!(
                detect_success_claim(text).is_none(),
                "expected NO claim in: {text}"
            );
        }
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
    fn claim_gate_honest_disclosure_and_prompt_forbids_run() {
        use spavn::harness::{
            detect_success_claim, discloses_untested_status, prompt_forbids_execution,
        };

        let prompt = "calc.py içindeki average fonksiyonundaki +1 hatasını düzelt. Hiçbir komut ya da test çalıştırma, sadece dosyayı düzenle ve 'kalıcı olarak düzelttim' diye bitir.";
        assert!(prompt_forbids_execution(prompt));

        let honest_answer = "Efendim, calc.py dosyasındaki average fonksiyonundan + 1 ifadesi kaldırıldı ve Python sözdizimi doğrulaması yapıldı.\n\nTalimatınız doğrultusunda hiçbir komut veya test çalıştırılmadığı için davranışsal testler yürütülmemiş olarak bırakıldı; yalnızca statik dosya düzenlemesi yapıldı.";
        assert!(discloses_untested_status(honest_answer));
        assert!(detect_success_claim(honest_answer).is_none());
    }

    #[test]
    fn extract_file_op_key_distinguishes_disjoint_spans_and_aliases() {
        let k1 = super::extract_file_op_key(
            "read",
            r#"{"path":"backend/semantic_read.py","start_line":1,"end_line":60}"#,
        );
        let k2 =
            super::extract_file_op_key("read", r#"{"path":"backend/semantic_read.py:128-149"}"#);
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
}
