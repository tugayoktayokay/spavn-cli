#[cfg(unix)]
mod bridge;
mod context;
mod tool_call_loop_guard;

#[cfg(unix)]
pub(crate) use bridge::*;
pub(crate) use context::*;
use tool_call_loop_guard::{render_tool_call_loop_redirect, LoopGuardCall, ToolCallLoopGuard};

use spavn::config::{load_user_config, tr_en};
use spavn::harness::*;
use spavn::hud::{
    render_assistant_footer, render_assistant_header, term_size, truncate_ansi_to_width,
    truncate_ansi_to_width_middle, visible_width, LiveSpinner, MarkdownStreamRenderer,
};
use spavn::router::{resolve_endpoint, stream_chat_completion, ChatMessage, ModelEndpoint};
use spavn::session::{
    append_message, evict_old_skill_blocks, perform_auto_compact, rewrite_session,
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

/// Route every turn-loop `println!` through `hud::emit_line` so Full-Screen TUI mode
/// captures tool cards and status notices cleanly into the live viewport without ever
/// writing raw stdout lines over the floating bottom composer.
macro_rules! println {
    () => {
        spavn::hud::emit_line("")
    };
    ($($arg:tt)*) => {
        spavn::hud::emit_line(&format!($($arg)*))
    };
}

pub(crate) const CYAN: &str = "\x1b[36m";
pub(crate) const DIM: &str = "\x1b[2m";
pub(crate) const BOLD: &str = "\x1b[1m";
pub(crate) const GREEN: &str = "\x1b[32m";
pub(crate) const YELLOW: &str = "\x1b[33m";
pub(crate) const MAGENTA: &str = "\x1b[35m";
pub(crate) const RED: &str = "\x1b[31m";
pub(crate) const RESET: &str = "\x1b[0m";

pub(crate) use spavn::harness::LOCAL_READ_BUDGET;

/// Investigation budgets keep diagnosis turns timeboxed like OMP: after the soft budget the
/// model is reminded on every interval to either edit or report verified findings; at the
/// hard budget non-mutation tools are locked and only edit/write (or a final answer) remain.
pub(crate) const LOCAL_INVESTIGATION_SOFT: usize = 8;
pub(crate) const CLOUD_INVESTIGATION_SOFT: usize = 16;
pub(crate) const LOCAL_INVESTIGATION_HARD: usize = 12;
pub(crate) const CLOUD_INVESTIGATION_HARD: usize = 64;
pub(crate) const INVESTIGATION_NUDGE_INTERVAL: usize = 4;

pub(crate) fn investigation_soft_budget(local: bool) -> usize {
    if local {
        LOCAL_INVESTIGATION_SOFT
    } else {
        CLOUD_INVESTIGATION_SOFT
    }
}

pub(crate) fn investigation_hard_budget(local: bool) -> usize {
    if local {
        LOCAL_INVESTIGATION_HARD
    } else {
        CLOUD_INVESTIGATION_HARD
    }
}

pub(crate) fn investigation_hard_locked(
    consecutive_investigation_steps: usize,
    local: bool,
) -> bool {
    consecutive_investigation_steps >= investigation_hard_budget(local)
}

/// Tools that may still run after the hard investigation budget is exhausted: mutations
/// (which reset the investigation streak) and task-list bookkeeping.
pub(crate) fn investigation_tool_allowed_when_locked(tool_name: &str) -> bool {
    let lower = tool_name.trim().to_lowercase();
    is_mutation_tool_name(&lower) || lower == "todo"
}

pub(crate) fn investigation_nudge_due(consecutive: usize, local: bool) -> bool {
    let soft = investigation_soft_budget(local);
    consecutive >= soft
        && consecutive < investigation_hard_budget(local)
        && (consecutive - soft) % INVESTIGATION_NUDGE_INTERVAL == 0
}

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
        // Re-running the tests after an edit is the point of the edit.
        if is_shell_tool_name(tool_prefix) {
            return false;
        }
        let matches_raw = !p_str.is_empty() && k.contains(p_str);
        let matches_resolved = !resolved_p.is_empty() && k.contains(resolved_p);
        !matches_raw && !matches_resolved
    });
}

fn is_shell_tool_name(name: &str) -> bool {
    matches!(name, "bash" | "run_command" | "shell" | "exec")
}

/// A repeated call that returns something new (a poll, a re-run test, a fresh page snapshot) is
/// progress, not a loop: restarts its counters and returns `true`. Mutations keep counting, so
/// `A -> B -> A` edit loops still trip, and so do the harness's own `[SPAVN ...]` notices.
pub(crate) fn note_call_result(
    last_results: &mut std::collections::HashMap<String, u64>,
    sig_counts: &mut std::collections::HashMap<String, usize>,
    failure_counts: &mut std::collections::HashMap<String, usize>,
    (tool_name, sig_key, target): (&str, &str, &str),
    output: &str,
) -> bool {
    use std::hash::{Hash, Hasher};
    if is_mutation_tool_name(tool_name) || output.starts_with("[SPAVN ") {
        return false;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    output.hash(&mut hasher);
    let hash = hasher.finish();
    let changed = last_results
        .insert(sig_key.to_string(), hash)
        .is_some_and(|prev| prev != hash);
    if changed {
        sig_counts.insert(sig_key.to_string(), 1);
        let err_target = format!("err_target:{tool_name}:{target}");
        let err_sig = format!("{tool_name}:{target}:");
        failure_counts.retain(|k, _| {
            k != sig_key && (target.is_empty() || (*k != err_target && !k.starts_with(&err_sig)))
        });
    }
    changed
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

/// Feeds a finished background job into the verification state: a test run that went to the
/// background earns its level only now that its exit is known.
fn settle_background_test(
    failed_tests: &mut FailedTestRuns,
    highest: &mut VerificationLevel,
    n: &tools::shell::BgJobCompletionNotice,
) {
    let level = failed_tests.observe_job_exit(&n.job_id, n.exit_code, n.timed_out, &n.tail_preview);
    if failed_tests.is_open() {
        *highest = (*highest).min(VerificationLevel::Compile);
    } else if level > *highest {
        *highest = level;
    }
}

/// Headless desktop driver: the app sends prompts over the bridge socket, the CLI runs each turn
/// and streams its events back.
///
/// The session lock is never held across a turn. The bridge reader thread answers
/// `approval.answer`, `slash.exec` and `state.get` while a turn runs, and the turn itself blocks on
/// approvals, so holding the lock would deadlock the first approval prompt.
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
    let workspace_cwd_for_schema = ctx.effective_workspace_cwd();
    let mut tools_spec = tools::tool_definitions_for_turn_with_session_in(
        ctx.phase,
        endpoint.is_local(),
        &turn_prompt,
        &mut ctx.unlocked_local_tools,
        &workspace_cwd_for_schema,
    );
    let mut browser_available = tools_spec.as_array().is_some_and(|arr| {
        arr.iter().any(|t| {
            t.get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                == Some("browser")
        })
    });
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
    let mut verification_nudges = 0usize;
    let mut removal_gate_rounds = 0usize;
    let mut removal_footer: Option<String> = None;
    let mut suite_auto_ran = false;
    // TTSR-style: each rule warning text is emitted at most once per turn so a
    // repeated model answer cannot loop the turn.
    let mut ttsr_emitted: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Edits before this turn are not part of the baseline comparison.
    let undo_floor = ctx.undo_stack.len();
    // Every file this turn changes, including through shell commands the edit tools never
    // saw (`sed -i`, `cat >`, `rm`), is judged against this snapshot.
    let turn_tree = (ctx.default_host == "local")
        .then(|| worktree::TurnBaseline::capture(&ctx.effective_workspace_cwd()));
    gate_set_tampered(false);
    let mut tamper_nudged = false;
    let mut tamper_footer: Option<String> = None;
    let mut version_nudged = false;
    let mut version_footer: Option<String> = None;
    let mut browser_verified_in_turn = false;
    let mut ui_visual_nudged = false;
    let mut fallback_steps: usize = 0;
    // Wall-clock windows of this turn's local shell calls. A file changed outside every
    // window and outside the edit tools is the user's (an editor save), not the model's.
    let mut shell_windows: Vec<(std::time::SystemTime, std::time::SystemTime)> = Vec::new();
    let mut last_call_start = std::time::SystemTime::now();
    // Scan after each shell call to date deletions exactly; switched off when a scan is slow
    // (huge repository) and left to the final scan.
    let mut per_call_scan = true;
    // A deletion has no mtime: it is dated when the scan first sees it.
    let mut deletions_seen: std::collections::HashMap<std::path::PathBuf, std::time::SystemTime> =
        std::collections::HashMap::new();
    let mut modified_files_in_turn: Vec<String> = Vec::new();
    let mut unverified_edits_per_file: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut mutation_epoch = 0usize;
    let mut last_gate_passed_epoch: Option<usize> = None;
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
    let mut inv_blocked_rounds = 0usize;
    let mut last_call_results: std::collections::HashMap<String, u64> =
        std::collections::HashMap::new();
    let mut tool_call_loop_guard = ToolCallLoopGuard::omp_default();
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

    // Tool history below this index is the current turn; the removal completion gate only
    // trusts evidence produced while working on the current request.
    let turn_start_idx = messages.len();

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
                if !quiet {
                    println!(
                        "\n{}⚡ [Live Steer Injected Into Active Turn]: {}{}{}",
                        YELLOW, BOLD, sm, RESET
                    );
                }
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
                settle_background_test(&mut failed_tests, &mut highest_verification_level, &n);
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
            fallback_steps += 1;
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
        // Tools audit under the model that actually issued the call: an escalated step used to be
        // recorded under the session model, and callers that never set it left `"default"`.
        if ctx.current_model != step_endpoint.key {
            ctx.current_model = step_endpoint.key.clone();
        }
        spavn::session::record_session_model_use(session_file, &step_endpoint.key);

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
        // Full-Screen TUI: stream raw markdown into the viewport so the in-flight answer is
        // rendered by the same chat markdown path (and wraps at the live width) as the
        // committed message. Inline mode keeps the incremental renderer.
        let stream_content = |chunk: &str| {
            if hud::is_fullscreen_active() {
                hud::stream_live_markdown(chunk);
            } else {
                md_renderer.borrow_mut().push(chunk);
            }
        };
        let finish_content = || {
            if !hud::is_fullscreen_active() {
                md_renderer.borrow_mut().finish();
            }
        };
        total_turn_steps += 1;
        let adaptive_effort = select_adaptive_reasoning_effort(
            failed_tests.is_open(),
            tool_failure_streak,
            repeat_count,
            turn_had_mutations,
            total_turn_steps,
        );
        spavn::router::set_turn_reasoning_effort(Some(adaptive_effort));
        if quiet {
            emit_quiet_progress("llm", total_turn_steps, &step_endpoint.key);
        }
        // The model whose output this step actually carries: a failover replaces it, and the
        // footer must not credit the local model for a cloud answer.
        let mut answered_by = step_endpoint.key.clone();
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
                stream_content(content_delta);
            },
        ) {
            Ok(r) => r,
            Err(err) => {
                if content_started.get() {
                    finish_content();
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
                            stream_content(c);
                        },
                    );
                    if content_started.get() {
                        finish_content();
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
                                if let Some(hint) = spavn::router::local_network_block_hint(
                                    &local_err2,
                                    &step_endpoint.base_url,
                                ) {
                                    println!("{}   {}{}", YELLOW, hint, RESET);
                                }
                            }
                            let fallback_ep = resolve_endpoint(fb_key);
                            fallback_steps += 1;
                            answered_by = fallback_ep.key.clone();
                            if ctx.current_model != fallback_ep.key {
                                ctx.current_model = fallback_ep.key.clone();
                            }
                            spavn::session::record_session_model_use(
                                session_file,
                                &fallback_ep.key,
                            );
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
                                    stream_content(c);
                                },
                            );
                            if content_started.get() {
                                finish_content();
                            }
                            if !quiet {
                                hud::close_thinking_box_if_open();
                            }
                            fb_spinner.stop();
                            fb_res?
                        }
                    }
                } else if escalated_cloud && partial_content.borrow().is_empty() {
                    // The cloud model is only a helper for a stuck local loop; if it is
                    // unreachable (bad key, 404, no credits) keep working locally instead of
                    // aborting the whole task.
                    if !quiet {
                        println!(
                            "\n{}⚠️  {} ({}) — {}{}",
                            YELLOW,
                            tr_en(
                                "Bulut yükseltmesi başarısız, yerel modelle devam ediliyor",
                                "Cloud escalation failed, continuing with the local model"
                            ),
                            err,
                            endpoint.key,
                            RESET
                        );
                    }
                    answered_by = endpoint.key.clone();
                    let (local_view, _) = prepare_context_window(
                        endpoint,
                        messages,
                        session_file,
                        endpoint.context_window_tokens(),
                        total_turn_steps,
                        &mut last_observed_total_tokens,
                        &mut file_read_spans,
                        ctx,
                        quiet,
                    );
                    stream_chat_completion(
                        endpoint,
                        &local_view,
                        &tools_spec,
                        |think_delta| {
                            if !quiet {
                                hud::stream_thinking_delta(think_delta, show_thinking);
                            }
                        },
                        |c| {
                            partial_content.borrow_mut().push_str(c);
                        },
                    )?
                } else {
                    return Err(err);
                }
            }
        };

        if content_started.get() {
            finish_content();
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
        let ttsr_fresh: Vec<String> = assistant_msg
            .content
            .as_deref()
            .map(|c| spavn::rules::text_rule_warnings(&ctx.effective_workspace_cwd(), c))
            .unwrap_or_default()
            .into_iter()
            .filter(|w| ttsr_emitted.insert(w.clone()))
            .collect();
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

        let assistant_text_for_loop_guard = assistant_msg.content.clone().unwrap_or_default();
        if let Some(tool_calls) = assistant_msg.tool_calls {
            // Waiting for a job or updating the task list diagnoses nothing.
            if tool_calls
                .iter()
                .any(|tc| !matches!(tc.function.name.trim(), "wait" | "todo"))
            {
                consecutive_investigation_steps += 1;
            }
            let tool_msg_start = messages.len();
            let loop_guard_specs: Vec<(String, String, String)> = tool_calls
                .iter()
                .map(|tc| {
                    (
                        tc.id.clone(),
                        tc.function.name.trim().to_string(),
                        tc.function.arguments.clone(),
                    )
                })
                .collect();
            let inv_locked_now =
                investigation_hard_locked(consecutive_investigation_steps, endpoint.is_local());
            let inv_any_allowed_call = tool_calls
                .iter()
                .any(|tc| investigation_tool_allowed_when_locked(&tc.function.name));
            if inv_locked_now && !inv_any_allowed_call {
                inv_blocked_rounds += 1;
            }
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
                if inv_locked_now
                    || !is_batchable(&batch_calls[batch_idx].0, &batch_calls[batch_idx].1, ctx)
                {
                    batch_idx += 1;
                    continue;
                }
                let start = batch_idx;
                while batch_idx < batch_calls.len()
                    && !inv_locked_now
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
            let total_tool_calls = tool_calls.len();
            if !quiet && total_tool_calls > 1 {
                println!("{}", hud::toolcard::batch_header(total_tool_calls));
            }
            for (idx, tc) in tool_calls.into_iter().enumerate() {
                let tree_pos = hud::toolcard::TreePos::from_batch(idx, total_tool_calls);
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

                if inv_locked_now && !investigation_tool_allowed_when_locked(&tool_name) {
                    prefetched.remove(&idx);
                    let blocked_output = format!(
                        "[SPAVN INVESTIGATION BUDGET EXHAUSTED ({} consecutive investigation steps without an edit; hard limit {})]: Investigation tools are locked for this turn. Do NOT read, search, grep, or run more device/repo diagnostics. Based on the evidence already gathered, either make the minimal edit now (edit/write) or stop calling tools and answer the user with: root cause, evidence, what remains unverified, and the next concrete step.",
                        consecutive_investigation_steps,
                        investigation_hard_budget(step_endpoint.is_local())
                    );
                    if !quiet {
                        println!(
                            "\n{}⚡ [SPAVN Investigation Budget: `{}` blocked (hard limit)]{}",
                            YELLOW, tool_name, RESET
                        );
                    }
                    let tool_msg = ChatMessage::tool_result(tc.id, tool_name, blocked_output);
                    append_message(session_file, &tool_msg);
                    messages.push(tool_msg);
                    continue;
                }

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
                // Where a local shell call starts: it locates the test run it may contain.
                let shell_cwd_before = (ctx.default_host == "local").then(|| {
                    if ctx.last_cwd.is_dir() {
                        ctx.last_cwd.clone()
                    } else {
                        ctx.policy.cwd.clone()
                    }
                });
                let (mut tool_output, tool_ms) = if quiet {
                    emit_quiet_progress(
                        "tool",
                        total_turn_steps,
                        &format!("{} {}", tool_name, summary_for_task),
                    );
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
                    let prefix = hud::toolcard::header_prefix(&tool_name, tree_pos);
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
                                        .or_else(|| v.get("file_path"))
                                        .or_else(|| v.get("file"))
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
                    last_call_start = std::time::SystemTime::now();
                    failed_tests.note_call_start(last_call_start);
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

                let result_changed = note_call_result(
                    &mut last_call_results,
                    &mut canonical_sig_counts,
                    &mut tool_failure_counts,
                    (&tool_name, &sig_key, &target_hint),
                    &tool_output,
                );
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
                    consecutive_investigation_steps = 0;
                    inv_blocked_rounds = 0;
                    turn_had_mutations = true;
                    highest_verification_level = VerificationLevel::None;
                    failed_tests.note_mutation();
                    for snap in ctx.undo_stack.iter().rev() {
                        if snap.description != "ast_grep" {
                            break;
                        }
                        if !modified_files_in_turn.contains(&snap.target) {
                            modified_files_in_turn.push(snap.target.clone());
                        }
                        mutation_epoch += 1;
                    }
                }

                if matches!(
                    tool_name.as_str(),
                    "edit" | "edit_file" | "replace" | "write" | "write_file"
                ) {
                    if tool_output.starts_with("Successfully ") {
                        consecutive_investigation_steps = 0;
                        inv_blocked_rounds = 0;
                        turn_had_mutations = true;
                        highest_verification_level = VerificationLevel::None;
                        failed_tests.note_mutation();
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
                                    if !spavn::harness::ui_visual_files(std::slice::from_ref(
                                        &resolved_p,
                                    ))
                                    .is_empty()
                                    {
                                        browser_verified_in_turn = false;
                                    }
                                    mutation_epoch += 1;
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
                                tool_failure_counts.retain(|k, _| {
                                    let tool = k.strip_prefix("err_target:").unwrap_or(k);
                                    let tool = tool.split(':').next().unwrap_or("");
                                    !is_shell_tool_name(tool)
                                        && !k.contains(&p_str)
                                        && !k.contains(&resolved_p)
                                });
                            }
                            if hit_unverified_streak {
                                tool_output.push_str(
                                    "\n\n[SPAVN EDIT DISCIPLINE]: You modified this file 3+ times in a row without running a verification check. Run a real build/test command via `bash` now before editing it again.",
                                );
                            }
                        }
                    }
                } else if tool_name == "browser" {
                    let is_close =
                        serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                            .ok()
                            .and_then(|v| v.get("op").and_then(|s| s.as_str()).map(str::to_string))
                            .is_some_and(|op| op.eq_ignore_ascii_case("close"));
                    let ok = !tool_output.starts_with("Browser error:")
                        && !tool_output.contains("<auto_error_context>");
                    if ok && !is_close {
                        browser_verified_in_turn = true;
                    }
                } else if matches!(
                    tool_name.as_str(),
                    "bash" | "run_command" | "shell" | "exec"
                ) {
                    unverified_edits_per_file.clear();
                    let succeeded = !tool_output.contains("(exit code ")
                        && !tool_output.contains("<auto_error_context>")
                        && !tools::has_compiler_or_test_error_signature(&tool_output);
                    // An explicit `host` argument wins over the session's default host.
                    let explicit_host =
                        serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                            .ok()
                            .and_then(|v| {
                                ["host", "target"].iter().find_map(|k| {
                                    v.get(*k)
                                        .and_then(|h| h.as_str())
                                        .map(str::trim)
                                        .filter(|h| !h.is_empty())
                                        .map(str::to_string)
                                })
                            });
                    let is_remote_call = explicit_host
                        .as_deref()
                        .map_or(ctx.default_host != "local", |h| h != "local");
                    let cmd_level = if is_remote_call {
                        failed_tests.observe_remote(
                            &tc.function.arguments,
                            succeeded,
                            &tool_output,
                            &modified_files_in_turn,
                        )
                    } else {
                        failed_tests.observe_with_output(
                            &tc.function.arguments,
                            succeeded,
                            &tool_output,
                            &modified_files_in_turn,
                            shell_cwd_before.as_deref(),
                        )
                    };
                    // Restarting a service or writing a file, here or over ssh, is work, not
                    // diagnosis.
                    let changes_state =
                        serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                            .ok()
                            .and_then(|v| {
                                v.get("command")
                                    .or_else(|| v.get("cmd"))
                                    .and_then(|c| c.as_str())
                                    .map(spavn::spavn_engine::shell_command_mutates)
                            })
                            .unwrap_or(false);
                    if succeeded && changes_state {
                        consecutive_investigation_steps = 0;
                        inv_blocked_rounds = 0;
                    }
                    if !is_remote_call {
                        shell_windows.push((last_call_start, std::time::SystemTime::now()));
                        // A script that rewrites files is an edit, not more diagnosis. Skip the
                        // directory walk while the streak is still short.
                        if consecutive_investigation_steps
                            >= investigation_soft_budget(step_endpoint.is_local()) / 2
                            && worktree::modified_since(&ctx.last_cwd, last_call_start)
                        {
                            consecutive_investigation_steps = 0;
                            inv_blocked_rounds = 0;
                        }
                        if let (Some(tree), true) = (&turn_tree, per_call_scan) {
                            let scan_started = std::time::Instant::now();
                            for ch in tree.changes() {
                                if ch.mtime.is_none() {
                                    deletions_seen
                                        .entry(ch.path.clone())
                                        .or_insert(last_call_start);
                                }
                            }
                            if scan_started.elapsed() > std::time::Duration::from_millis(500) {
                                per_call_scan = false;
                            }
                        }
                    }
                    if cmd_level >= VerificationLevel::Test {
                        gate_stat_add(GateStat::ModelTestRun);
                    }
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
                if guard_decision == LoopGuardDecision::Warn && !result_changed {
                    tool_output.push_str(&format!(
                        "\n\n[SPAVN LOOP GUARD (count={})]: `{}` was called with the same arguments and gave nothing new. Use what you already have or change the approach.",
                        effective_count, tool_name
                    ));
                }

                let is_err_tool = tool_output.starts_with("Edit error")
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
                    let body = if is_err_tool || hud::compact_tool_cards() {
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
                            println!("{}", hud::toolcard::rail_row_in_tree(row, full_w, tree_pos));
                        }
                    }
                    let raw_footer = hud::toolcard::footer_line_in_tree(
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
                        tree_pos,
                    );
                    let (trunc_footer, _) = truncate_ansi_to_width(&raw_footer, full_w);
                    println!("{}", trunc_footer);
                }

                let tool_output = spavn::spill::clamp_tool_result(&tool_name, tool_output);
                let tool_msg = ChatMessage::tool_result(tc.id, tool_name, tool_output);
                append_message(session_file, &tool_msg);
                messages.push(tool_msg);
            }
            if loop_guard_stopped {
                break;
            }
            let mut result_by_call_id: std::collections::HashMap<&str, &str> =
                std::collections::HashMap::new();
            for msg in messages.iter().skip(tool_msg_start) {
                if msg.role == "tool" {
                    if let Some(id) = msg.tool_call_id.as_deref() {
                        result_by_call_id.insert(id, msg.content.as_deref().unwrap_or_default());
                    }
                }
            }
            let loop_guard_calls: Vec<LoopGuardCall> = loop_guard_specs
                .iter()
                .map(|(id, name, args)| {
                    let result = result_by_call_id.get(id.as_str()).copied().unwrap_or("");
                    LoopGuardCall::new(name.clone(), args.clone(), result)
                })
                .collect();
            if let Some(detection) =
                tool_call_loop_guard.record_turn(&assistant_text_for_loop_guard, &loop_guard_calls)
            {
                if !quiet {
                    println!(
                        "\n{}⚡ [SPAVN Tool-Call Loop Redirect: `{}` repeated across {} turns]{}",
                        YELLOW, detection.tool_name, detection.count, RESET
                    );
                }
                let redirect = ChatMessage::user(render_tool_call_loop_redirect(&detection));
                append_message(session_file, &redirect);
                messages.push(redirect);
            }
            if investigation_nudge_due(consecutive_investigation_steps, step_endpoint.is_local()) {
                if let Some(last_tool_msg) = messages.last_mut() {
                    if last_tool_msg.role == "tool" {
                        let nudge_note = format!(
                            "\n\n[SPAVN FOCUS GATE ({} consecutive investigation steps without an edit; soft budget {}, hard limit {})]: You are spending too long diagnosing. Stop decompiling/grepping system/framework internals or repeating similar probes. Either apply the minimal surgical edit now or give the user a concise verified finding, the evidence for it, what remains unverified, and the next concrete experiment. If the user asked for a review or analysis, keep going only while each step adds new evidence. At {} steps all read/search/shell tools are locked for this turn — only edit/write or a final answer remain.",
                            consecutive_investigation_steps,
                            investigation_soft_budget(step_endpoint.is_local()),
                            investigation_hard_budget(step_endpoint.is_local()),
                            investigation_hard_budget(step_endpoint.is_local())
                        );
                        if let Some(c) = &mut last_tool_msg.content {
                            c.push_str(&nudge_note);
                        }
                    }
                }
            }
            if inv_locked_now && !inv_any_allowed_call && inv_blocked_rounds > 3 {
                let stop_note = "[SPAVN INVESTIGATION BUDGET STOP]: The model kept requesting investigation tools after the hard limit. Turn stopped so the user can intervene or redirect.";
                if !quiet {
                    println!("\n{}⚡ [{}]{}", YELLOW, stop_note, RESET);
                }
                let stop_msg = ChatMessage::user(stop_note.to_string());
                append_message(session_file, &stop_msg);
                messages.push(stop_msg);
                break;
            }
            if !ttsr_fresh.is_empty() {
                if let Some(tool_msg) = messages
                    .iter_mut()
                    .skip(tool_msg_start)
                    .find(|m| m.role == "tool")
                {
                    if let Some(content) = &mut tool_msg.content {
                        content.push_str(
                            "\n\n[SPAVN TTSR RULE WARNING — project rules matched your output]:\n",
                        );
                        content.push_str(&ttsr_fresh.join("\n\n"));
                        rewrite_session(session_file, messages);
                    }
                }
            }
            continue;
        }

        if !ttsr_fresh.is_empty() {
            if !quiet {
                println!(
                    "\n{}⚡ [SPAVN TTSR: {} project rule warning(s) matched your output]{}",
                    YELLOW,
                    ttsr_fresh.len(),
                    RESET
                );
            }
            let warn_msg = ChatMessage::user(format!(
                "[SPAVN TTSR RULE WARNING — project rules matched your output; revise or justify in your next response]:\n{}",
                ttsr_fresh.join("\n\n")
            ));
            append_message(session_file, &warn_msg);
            messages.push(warn_msg);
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
                settle_background_test(&mut failed_tests, &mut highest_verification_level, &n);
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
            if quiet {
                emit_quiet_progress(
                    "recovery",
                    total_turn_steps,
                    &format!("empty-stop {}/2", empty_stop_retries),
                );
            } else {
                println!(
                    "\n{}⚡ [SPAVN Turn Recovery: Empty response detected ({}/2) → process continuing automatically...]{}",
                    YELLOW, empty_stop_retries, RESET
                );
            }
            let empty_nudge = ChatMessage::user(build_empty_stop_nudge(reasoning_trimmed.len()));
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
                    if hud::is_fullscreen_active() {
                        hud::stream_live_markdown(&recovered_from_reasoning);
                    } else {
                        let mut r = MarkdownStreamRenderer::new();
                        r.push(&recovered_from_reasoning);
                        r.finish();
                    }
                }
                if let Some(last_m) = messages.last_mut() {
                    last_m.content = Some(recovered_from_reasoning.clone());
                }
                rewrite_session(session_file, messages);
                if !quiet {
                    render_assistant_footer(
                        &answered_by,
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
        if (looks_like_premature_stop || looks_like_phantom_code) && premature_stop_retries < 2 {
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

        // Completion-claim verification: a removal answer must not ignore another copy that
        // the model's own earlier tool output listed. The paths exist on disk independently of
        // any git worktree, so this runs before mutation/tamper gates and before any early break.
        let final_text_now = assistant_msg.content.as_deref().unwrap_or("").trim();
        if spavn::harness::removal_guard::claims_removal(final_text_now) {
            let mut candidates = Vec::new();
            for m in messages.iter().skip(turn_start_idx) {
                if m.role == "tool" {
                    if let Some(content) = m.content.as_deref() {
                        spavn::harness::removal_guard::extend_app_paths_from_text(
                            content,
                            &mut candidates,
                        );
                    }
                }
            }
            let survivors = spavn::harness::removal_guard::surviving_claimed_artifacts(
                final_text_now,
                &candidates,
                |p| spavn::config::expand_user_path(p).exists(),
            );
            if !survivors.is_empty() {
                if removal_gate_rounds < 2 {
                    removal_gate_rounds += 1;
                    if !quiet {
                        println!(
                            "\n{}⚡ [SPAVN {} ({}/2): {} still exist]{}",
                            YELLOW,
                            tr_en("Kaldırma Doğrulama Kapısı", "REMOVAL VERIFICATION GATE"),
                            removal_gate_rounds,
                            survivors.len(),
                            RESET
                        );
                    }
                    let nudge = ChatMessage::user(
                        spavn::harness::removal_guard::removal_gate_message(&survivors),
                    );
                    append_message(session_file, &nudge);
                    messages.push(nudge);
                    continue;
                }
                removal_footer = Some(format!(
                    "\n⚠ Kaldırma doğrulanamadı — hâlâ mevcut: {}",
                    survivors.join(", ")
                ));
            }
        }

        // Files changed outside the edit tools (shell `sed -i`, `cat >`, scripts, `rm`) count
        // as edits too: they need the suite like any other edit. A change newer than the last
        // green run voids it.
        let mut tamper_findings: Vec<tamper::TamperFinding> = Vec::new();
        let mut version_bump_detail: Option<String> = None;
        if let Some(tree) = &turn_tree {
            let slack = std::time::Duration::from_secs(2);
            let in_a_shell_call = |t: std::time::SystemTime| {
                shell_windows
                    .iter()
                    .any(|(s, e)| t >= s.checked_sub(slack).unwrap_or(*s) && t <= *e + slack)
            };
            let changes = tree.changes();
            let mut newest_change: Option<std::time::SystemTime> = None;
            for ch in &changes {
                let by_edit_tool = modified_files_in_turn
                    .iter()
                    .any(|m| std::path::Path::new(m) == ch.path.as_path());
                // Not the model's: outside its shell calls and never touched by an edit tool.
                let attributable = by_edit_tool
                    || match ch.mtime {
                        Some(t) => in_a_shell_call(t),
                        // A deletion is the model's once a per-call scan saw it appear; when
                        // per-call scans were switched off nothing says otherwise.
                        None => deletions_seen.contains_key(&ch.path) || !per_call_scan,
                    };
                if !attributable {
                    continue;
                }
                let p = ch.path.to_string_lossy().to_string();
                if !modified_files_in_turn
                    .iter()
                    .any(|m| std::path::Path::new(m) == ch.path.as_path())
                {
                    modified_files_in_turn.push(p.clone());
                    turn_had_mutations = true;
                }
                let at = ch.mtime.unwrap_or_else(|| {
                    *deletions_seen
                        .entry(ch.path.clone())
                        .or_insert_with(std::time::SystemTime::now)
                });
                newest_change = newest_change.max(Some(at));
                let before = tree.pre_turn_content(&ch.path);
                let after = (ch.kind != worktree::ChangeKind::Deleted)
                    .then(|| std::fs::read_to_string(&ch.path).ok())
                    .flatten();
                if let (Some(Some(before_text)), Some(after_text)) = (&before, &after) {
                    if version_bump_detail.is_none() {
                        version_bump_detail = spavn::harness::version_guard::version_bump_detail(
                            &p,
                            before_text,
                            after_text,
                        );
                    }
                }
                if let Some(before) = before {
                    tamper_findings.extend(tamper::analyze_change(
                        &p,
                        before.as_deref(),
                        after.as_deref(),
                    ));
                }
            }
            if let Some(t) = newest_change {
                failed_tests.note_mutation_at(t);
                mutation_epoch += 1;
            }
        }

        // 4. Autonomous Zero-Stop Verification Gate after file edits (up to 4 auto-fix rounds).
        // An identical diagnostic means the previous round changed nothing relevant; re-sending
        // it just burns a whole API turn, so the gate stops nudging instead of looping.
        // Skip re-running once the gate already passed for the current `mutation_epoch` (e.g.
        // after a subsequent read-only test run with zero new file edits).
        if !modified_files_in_turn.is_empty()
            && auto_verify_rounds < 4
            && last_gate_passed_epoch != Some(mutation_epoch)
        {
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
            } else {
                last_gate_passed_epoch = Some(mutation_epoch);
                if highest_verification_level < VerificationLevel::Compile {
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
        }

        // 5. Structural Verification Gate (language-agnostic):
        // When a turn mutated files and observed verification is still below Test (or a failed
        // test was not re-run green), nudge once to run behavioral verification. On the follow-up
        // (or if the user asked not to run commands), accept the answer and append the factual
        // verification footer.
        if turn_had_mutations {
            // A red run may predate this turn's edits: re-run it on the pre-edit tree (exact
            // or nothing) so the model is not sent to "fix" a failure it did not cause.
            if gate_feature_enabled("SPAVN_GATE_BASELINE") {
                let jobs = failed_tests.baseline_jobs();
                if !jobs.is_empty() {
                    let snaps: Vec<(String, Option<String>)> = ctx
                        .undo_stack
                        .iter()
                        .skip(undo_floor)
                        .map(|u| (u.target.clone(), u.previous_content.clone()))
                        .collect();
                    for job in jobs {
                        if !quiet {
                            println!(
                                "\n{}⚡ [SPAVN {}: `{}`]{}",
                                YELLOW,
                                tr_en("Eski sürüm karşılaştırması", "BASELINE CHECK"),
                                job.cmd,
                                RESET
                            );
                        }
                        gate_stat_add(GateStat::Baseline);
                        let outcome =
                            run_baseline(&job, &snaps, std::time::Duration::from_secs(240));
                        let lvl = failed_tests.set_baseline(&job.run, outcome);
                        if lvl > highest_verification_level && !failed_tests.is_open() {
                            highest_verification_level = lvl;
                        }
                    }
                }
            }
            // A smoke/runtime pass is not proof the suite is green; for every touched project
            // whose suite no test command covered after the last edit, the gate asks for it
            // by name. A test run still in the background is not proof either.
            let suite_cmd = if failed_tests.is_open() {
                None
            } else {
                let root = ctx.effective_workspace_cwd();
                let unrun = failed_tests
                    .unsatisfied_suites(&suite_demands(root.as_path(), &modified_files_in_turn));
                format_suite_demands(root.as_path(), &unrun)
            };
            let suite_unproven = suite_cmd.is_some() || failed_tests.has_pending();
            // Weakened tests (skip added, assertions or tests removed, test config changed)
            // turn any green run into a false proof. The model is told once to restore them;
            // if they stay weakened the answer says so, whatever the suite reported.
            let tamper_findings = tamper::filter_legitimate_test_updates(
                tamper_findings,
                &ctx.current_prompt,
                &modified_files_in_turn,
            );
            let tampered = !tamper_findings.is_empty();
            if tampered && !tamper_nudged {
                tamper_nudged = true;
                gate_stat_add(GateStat::Nudge);
                let test_requested = tamper::prompt_targets_tests(&ctx.current_prompt);
                let msg = if test_requested {
                    format!(
                        "[SPAVN TEST INTEGRITY GATE]: Test assertions/tests changed: {}\nThe user appears to have asked for a test change. Do not adapt expectations to buggy code silently: if the test change merely blesses a bug, fix the implementation instead; if the test change is genuinely intended, state explicitly in your answer that tests were changed and why.",
                        tamper::describe(&tamper_findings)
                    )
                } else {
                    format!(
                        "[SPAVN TEST INTEGRITY GATE]: Restore the tests you weakened: {}\nDo not skip, delete or loosen tests to make them pass; fix the code under test, then run the suite. If the user asked for this test change, say so explicitly in your answer.",
                        tamper::describe(&tamper_findings)
                    )
                };
                if !quiet {
                    println!(
                        "\n{}⚡ [SPAVN {}]{}",
                        YELLOW,
                        tr_en("Test bütünlüğü kapısı", "TEST INTEGRITY GATE"),
                        RESET
                    );
                }
                let nudge = ChatMessage::user(msg);
                append_message(session_file, &nudge);
                messages.push(nudge);
                continue;
            }
            if tampered {
                tamper_footer = Some(format!(
                    "\n⚠ Testler zayıflatıldı / Tests were weakened: {}",
                    tamper::describe(&tamper_findings)
                ));
            }
            if let Some(detail) = version_bump_detail.clone() {
                let cwd_now = ctx.effective_workspace_cwd();
                let release_commit =
                    spavn::harness::version_guard::head_subject_is_release(&cwd_now);
                let prompt_mentions_release = ctx.current_prompt.to_lowercase().contains("release");
                if !release_commit && !prompt_mentions_release {
                    if !version_nudged {
                        version_nudged = true;
                        gate_stat_add(GateStat::Nudge);
                        if !quiet {
                            println!(
                                "\n{}⚡ [SPAVN {}]{}",
                                YELLOW,
                                tr_en("Sürüm bump kapısı", "VERSION BUMP GATE"),
                                RESET
                            );
                        }
                        let nudge = ChatMessage::user(format!(
                            "[SPAVN VERSION BUMP GATE]: Version fields changed: {detail}\nProject policy requires version bumps only in a `release:` commit. Commit the change with a subject starting `release:` (e.g. `release: bump versionName to 1.2.24`), or revert the version bump; do not finish with an uncommitted version bump."
                        ));
                        append_message(session_file, &nudge);
                        messages.push(nudge);
                        continue;
                    }
                    if version_footer.is_none() {
                        version_footer =
                            Some(format!("\n⚠ Sürüm bump'ı release commit'i değil: {detail}"));
                    }
                }
            }
            let skip_verification_for_non_code =
                spavn::harness::all_non_code_edits(&modified_files_in_turn)
                    && !failed_tests.is_open();
            if !skip_verification_for_non_code
                && verification_gate_needed(
                    highest_verification_level,
                    failed_tests.is_open(),
                    suite_unproven,
                )
            {
                let strong = failed_tests.is_open() || suite_unproven;
                // "Do not run anything" binds the gate too: it neither nudges for a suite nor
                // runs one, and the answer carries the unproven-suite footer instead.
                let user_forbids = !failed_tests.is_open()
                    && !failed_tests.has_pending()
                    && suite_cmd.is_some()
                    && user_forbids_running(&ctx.current_prompt);
                if !user_forbids && verification_nudge_allowed(verification_nudges, strong) {
                    let edited_tests = modified_files_in_turn.iter().any(|f| is_test_like_path(f));
                    let msg = verification_nudge_message(
                        highest_verification_level,
                        &failed_tests,
                        suite_cmd.as_deref(),
                        edited_tests,
                        verification_nudges,
                    );
                    verification_nudges += 1;
                    gate_stat_add(GateStat::Nudge);
                    if !quiet {
                        println!(
                            "\n{}⚡ [SPAVN {}: {:?}]{}",
                            YELLOW,
                            tr_en("Otonom Doğrulama Kapısı", "VERIFICATION GATE"),
                            highest_verification_level,
                            RESET
                        );
                    }
                    let nudge = ChatMessage::user(msg);
                    append_message(session_file, &nudge);
                    messages.push(nudge);
                    continue;
                } else if let Some(cmd) = suite_cmd.as_deref().filter(|_| {
                    !suite_auto_ran
                        && !failed_tests.is_open()
                        && !failed_tests.has_pending()
                        && gate_feature_enabled("SPAVN_GATE_AUTORUN")
                        && !user_forbids
                }) {
                    // The model ignored the nudges. Run the suite ourselves, through the same
                    // bash gate (access mode, approval, sandbox) as any model command, and hand
                    // the exact result back as a tool-style message.
                    suite_auto_ran = true;
                    gate_stat_add(GateStat::AutoRun);
                    if !quiet {
                        println!(
                            "\n{}⚡ [SPAVN {}: `{}`]{}",
                            YELLOW,
                            tr_en("Otomatik test koşusu", "AUTO TEST RUN"),
                            cmd,
                            RESET
                        );
                    }
                    // Foreground to the end (no auto-background): nothing would wait for a
                    // background job here, and the turn ends right after this run.
                    let args = serde_json::json!({
                        "command": cmd,
                        "timeout_sec": 900,
                        "auto_background_sec": 0
                    })
                    .to_string();
                    let cwd_before = if ctx.last_cwd.is_dir() {
                        ctx.last_cwd.clone()
                    } else {
                        ctx.policy.cwd.clone()
                    };
                    failed_tests.note_call_start(std::time::SystemTime::now());
                    // Same live spinner as model tool calls: a long suite must not look frozen.
                    let mut run_spinner = if quiet {
                        LiveSpinner::silent()
                    } else {
                        LiveSpinner::start(&format!(
                            "⚡ {}",
                            tr_en("Test paketi çalışıyor", "Test suite running")
                        ))
                    };
                    let out = execute_tool(ctx, "bash", &args);
                    run_spinner.stop();
                    let out = spavn::spill::clamp_tool_result("bash", out);
                    let ok = !out.contains("(exit code ")
                        && !out.contains("<auto_error_context>")
                        && !tools::has_compiler_or_test_error_signature(&out);
                    let lvl = failed_tests.observe_with_output(
                        &args,
                        ok,
                        &out,
                        &modified_files_in_turn,
                        Some(cwd_before.as_path()),
                    );
                    if lvl > highest_verification_level {
                        highest_verification_level = lvl;
                    }
                    let note = ChatMessage::user(if command_never_ran(&out) {
                        // Refused at the approval prompt or blocked by policy: the user's call
                        // stands. Nothing was proven, and the answer says so.
                        format!(
                            "[SPAVN AUTO TEST RUN — SPAVN tried to run `{}`, but it did not run]:\n{}\nDo not run it again. Tell the user the test suite was not run, and why.",
                            cmd, out
                        )
                    } else {
                        format!(
                            "[SPAVN AUTO TEST RUN — you did not run the suite, so SPAVN ran `{}`]:\n{}\n{}",
                            cmd,
                            out,
                            if failed_tests.is_open() {
                                "The suite is RED. Fix the cause in the code under test (do not weaken tests), then re-run it."
                            } else {
                                "Report this exact result to the user."
                            }
                        )
                    });
                    append_message(session_file, &note);
                    messages.push(note);
                    continue;
                } else {
                    let mut footer = verification_footer(highest_verification_level, &failed_tests);
                    if let Some(cmd) = &suite_cmd {
                        footer.push_str(&suite_unrun_footer(cmd));
                        gate_stat_add(GateStat::UnprovenFooter);
                    }
                    if let Some(c) = &mut assistant_msg.content {
                        if !c.contains("⚠ ") {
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
            if !browser_verified_in_turn
                && !ui_visual_nudged
                && !failed_tests.is_open()
                && !failed_tests.has_pending()
                && ctx.default_host == "local"
                && gate_feature_enabled("SPAVN_GATE_VISUAL")
                && !user_forbids_running(&ctx.current_prompt)
            {
                let ui_files = spavn::harness::ui_visual_files(&modified_files_in_turn);
                if !ui_files.is_empty() {
                    if !browser_available
                        && endpoint.is_local()
                        && ctx.phase == spavn::spavn_engine::AgentPhase::Code
                    {
                        ctx.unlocked_local_tools.insert("browser".to_string());
                        tools_spec = tools::tool_definitions_for_turn_with_session_in(
                            ctx.phase,
                            endpoint.is_local(),
                            &turn_prompt,
                            &mut ctx.unlocked_local_tools,
                            &workspace_cwd_for_schema,
                        );
                        browser_available = tools_spec.as_array().is_some_and(|arr| {
                            arr.iter().any(|t| {
                                t.get("function")
                                    .and_then(|f| f.get("name"))
                                    .and_then(|n| n.as_str())
                                    == Some("browser")
                            })
                        });
                    }
                    if browser_available {
                        ui_visual_nudged = true;
                        gate_stat_add(GateStat::Nudge);
                        if !quiet {
                            println!(
                                "\n{}⚡ [SPAVN {}]{}",
                                YELLOW,
                                tr_en("Görsel Doğrulama Kapısı", "VISUAL VERIFICATION GATE"),
                                RESET
                            );
                        }
                        let nudge =
                            ChatMessage::user(spavn::harness::ui_visual_nudge_message(&ui_files));
                        append_message(session_file, &nudge);
                        messages.push(nudge);
                        continue;
                    }
                }
            }
        }

        if let Some(f) = tamper_footer.take() {
            if let Some(c) = &mut assistant_msg.content {
                if !c.contains(&f) {
                    c.push_str(&f);
                }
            }
            if let Some(last_m) = messages.last_mut() {
                if last_m.role == "assistant" {
                    last_m.content = assistant_msg.content.clone();
                }
            }
            rewrite_session(session_file, messages);
            gate_stat_add(GateStat::UnprovenFooter);
            if !quiet {
                println!("\n{}{}{}", YELLOW, f.trim(), RESET);
            }
            gate_set_tampered(true);
        }
        if let Some(f) = removal_footer.take() {
            if let Some(c) = &mut assistant_msg.content {
                if !c.contains(&f) {
                    c.push_str(&f);
                }
            }
            if let Some(last_m) = messages.last_mut() {
                if last_m.role == "assistant" {
                    last_m.content = assistant_msg.content.clone();
                }
            }
            rewrite_session(session_file, messages);
            gate_stat_add(GateStat::UnprovenFooter);
            if !quiet {
                println!("\n{}{}{}", YELLOW, f.trim(), RESET);
            }
        }
        if let Some(f) = version_footer.take() {
            if let Some(c) = &mut assistant_msg.content {
                if !c.contains(&f) {
                    c.push_str(&f);
                }
            }
            if let Some(last_m) = messages.last_mut() {
                if last_m.role == "assistant" {
                    last_m.content = assistant_msg.content.clone();
                }
            }
            rewrite_session(session_file, messages);
            gate_stat_add(GateStat::UnprovenFooter);
            if !quiet {
                println!("\n{}{}{}", YELLOW, f.trim(), RESET);
            }
        }
        if turn_had_mutations {
            gate_set_final_green(
                !failed_tests.is_open() && failed_tests.green_run_seen() && !gate_tampered(),
            );
        }
        if fallback_steps > 0 && quiet {
            emit_quiet_progress(
                "fallback",
                total_turn_steps,
                &format!("{} ×{}", cfg.fallback_cloud_model, fallback_steps),
            );
        }
        if !quiet && (content_started.get() || result.usage.total_tokens > 0) {
            let footer_model = if fallback_steps > 0 {
                if answered_by == cfg.fallback_cloud_model {
                    format!("{} (fallback ×{})", answered_by, fallback_steps)
                } else {
                    format!(
                        "{} (fallback: {} ×{})",
                        answered_by, cfg.fallback_cloud_model, fallback_steps
                    )
                }
            } else {
                answered_by.clone()
            };
            render_assistant_footer(
                &footer_model,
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

pub(crate) fn format_quiet_progress_line(phase: &str, step: usize, detail: &str) -> String {
    let clean: String = detail
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let compact = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = compact.chars().take(160).collect();
    if clipped.is_empty() {
        format!("[spavn:progress] step={step} phase={phase}")
    } else {
        format!("[spavn:progress] step={step} phase={phase} {clipped}")
    }
}

fn emit_quiet_progress(phase: &str, step: usize, detail: &str) {
    use std::io::Write;
    let line = format_quiet_progress_line(phase, step, detail);
    let _ = writeln!(std::io::stderr(), "{line}");
}

pub(crate) fn build_empty_stop_nudge(reasoning_len: usize) -> &'static str {
    if reasoning_len >= 2000 {
        "[SPAVN EMPTY-STOP RECOVERY]: You only emitted long internal reasoning with no tool call and no visible response. If you were generating a very large file in one `write` call and hit the output limit, split it into smaller cohesive files (~400-500 lines each) or write a concise skeleton first and expand with `edit`. Call the next required tool or provide the final answer now."
    } else if reasoning_len > 0 {
        "[SPAVN EMPTY-STOP RECOVERY]: You only emitted internal reasoning with no tool call and no visible response. Call the next required tool or provide the final answer now."
    } else {
        "[SPAVN EMPTY-STOP RECOVERY]: You returned an empty response with no tool call and no text. Call the next required tool or provide the final answer now."
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod premature_stop_tests;
