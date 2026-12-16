use super::*;

/// Appends the server's `Retry-After` (seconds form) to the error text as `[retry-after=N]`.
pub(crate) fn retry_after_marker(response: &ureq::http::Response<ureq::Body>) -> String {
    response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|n| format!(" [retry-after={}]", n))
        .unwrap_or_default()
}

pub(crate) fn parse_http_status(err: &str) -> Option<u16> {
    let rest = &err[err.find("HTTP ")? + 5..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

pub(crate) fn parse_retry_after_secs(err: &str) -> Option<u64> {
    let rest = &err[err.find("[retry-after=")? + 13..];
    rest.split(']').next()?.parse().ok()
}

pub(crate) fn is_retryable_upstream_error(err: &str) -> bool {
    if let Some(status) = parse_http_status(err) {
        return matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504 | 529);
    }
    // No HTTP status: only connection-level failures before any output streamed are safe to redo.
    err.contains("Upstream request failed")
        || err.contains("rate_limit")
        || err.contains("overloaded_error")
}

pub(crate) fn is_stream_truncation(err: &str) -> bool {
    if !err.starts_with("Stream read error") {
        return false;
    }
    // ureq reports an unexpected FIN mid-body as `UnexpectedEof` / "Peer disconnected";
    // the socket reset variants are the same event seen through a different syscall.
    [
        "Peer disconnected",
        "UnexpectedEof",
        "broken pipe",
        "Connection reset",
        "connection closed",
    ]
    .iter()
    .any(|marker| err.contains(marker))
}

thread_local! {
    static TURN_REASONING_EFFORT: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

/// Sets the adaptive `reasoning_effort` tier for the current turn's LLM call (thread-local).
pub fn set_turn_reasoning_effort(effort: Option<&'static str>) {
    TURN_REASONING_EFFORT.with(|c| c.set(effort));
}

pub(crate) fn current_turn_reasoning_effort() -> Option<&'static str> {
    TURN_REASONING_EFFORT.with(|c| c.get())
}

/// Applies `reasoning_effort` strictly on cloud OpenAI-compatible reasoning endpoints.
/// Never touches local `llama-server` endpoints (where some Jinja templates reject `medium`).
pub(crate) fn apply_adaptive_reasoning_effort(
    payload: &mut Value,
    endpoint: &ModelEndpoint,
    effort: &str,
) {
    if endpoint.is_local() || !matches!(effort, "low" | "medium" | "high") {
        return;
    }
    if std::env::var("SPAVN_ADAPTIVE_REASONING")
        .map(|v| v == "0" || v.eq_ignore_ascii_case("false"))
        .unwrap_or(false)
    {
        return;
    }
    let m = endpoint.model.to_lowercase();
    let supports_effort = m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.contains("gpt-5")
        || m.contains("deepseek-r1")
        || m.contains("qwq")
        || m.contains("reasoning");
    if supports_effort {
        payload["reasoning_effort"] = json!(effort);
    }
}

pub fn stream_chat_completion<FThink, FContent>(
    endpoint: &ModelEndpoint,
    messages: &[ChatMessage],
    tools: &Value,
    mut on_thinking: FThink,
    mut on_content: FContent,
) -> Result<CompletionResult, String>
where
    FThink: FnMut(&str),
    FContent: FnMut(&str),
{
    let delays_ms = [1200u64, 2500u64, 6000u64];
    let mut attempt = 0usize;
    loop {
        let res = if endpoint.is_anthropic() {
            stream_anthropic(endpoint, messages, tools, &mut on_thinking, &mut on_content)
        } else {
            stream_openai(endpoint, messages, tools, &mut on_thinking, &mut on_content)
        };
        match res {
            Ok(ok) => {
                // Single funnel for every model call (main turn, local retry, cloud fallback and
                // sub-agents), so --warn-cost/--max-cost can never miss a billed request.
                crate::state::record_model_cost(
                    &endpoint.model,
                    endpoint.is_local(),
                    ok.usage.prompt_tokens,
                    ok.usage.completion_tokens,
                );
                if endpoint.is_ollama() {
                    crate::router::refresh_ollama_context_window_async(
                        endpoint.base_url.clone(),
                        endpoint.model.clone(),
                    );
                }
                return Ok(ok);
            }
            Err(err) => {
                if attempt < delays_ms.len()
                    && !crate::is_interrupted()
                    && is_retryable_upstream_error(&err)
                {
                    // Honor Retry-After, capped so a hostile value cannot stall the agent.
                    let wait_ms = delays_ms[attempt]
                        .max(parse_retry_after_secs(&err).unwrap_or(0).min(30) * 1000);
                    attempt += 1;
                    crate::hud::set_spinner_label(&format!(
                        "⏳ Rate-limit/Throttling — retrying ({}/{})",
                        attempt,
                        delays_ms.len()
                    ));
                    std::thread::sleep(std::time::Duration::from_millis(wait_ms));
                    continue;
                }
                return Err(err);
            }
        }
    }
}

pub fn stream_openai<FThink, FContent>(
    endpoint: &ModelEndpoint,
    messages: &[ChatMessage],
    tools: &Value,
    mut on_thinking: FThink,
    mut on_content: FContent,
) -> Result<CompletionResult, String>
where
    FThink: FnMut(&str),
    FContent: FnMut(&str),
{
    let start = Instant::now();
    let mut ttft_ms: u128 = 0;

    let serialized_messages = serialize_messages_with_vision(messages);
    let mut payload = json!({
        "model": endpoint.model,
        "messages": serialized_messages,
        "stream": true,
        "stream_options": { "include_usage": true }
    });

    if endpoint.is_local() {
        payload["cache_prompt"] = json!(true);
        // Only a known window is pinned: forcing a guessed size makes Ollama allocate that KV cache.
        if endpoint.is_ollama() {
            if let Some(window) = endpoint.reported_context_window() {
                payload["num_ctx"] = json!(window);
            }
        }
    }
    if endpoint.base_url.contains("minimax") {
        payload["reasoning_split"] = json!(true);
    }
    if let Ok(effort) = std::env::var("SPAVN_REASONING_EFFORT") {
        apply_adaptive_reasoning_effort(&mut payload, endpoint, effort.trim());
    } else if let Some(effort) = current_turn_reasoning_effort() {
        apply_adaptive_reasoning_effort(&mut payload, endpoint, effort);
    }

    if let Some(arr) = tools.as_array() {
        if !arr.is_empty() {
            payload["tools"] = tools.clone();
        }
    }
    let body_str = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    let base_trimmed = endpoint.base_url.trim_end_matches('/');
    let url = if base_trimmed.contains("openai.azure.com") && !base_trimmed.contains("api-version=")
    {
        format!(
            "{}/chat/completions?api-version=2025-01-01-preview",
            base_trimmed
        )
    } else {
        format!("{}/chat/completions", base_trimmed)
    };

    enum StreamEvent {
        Line(String),
        Failed(String),
        End,
    }

    let (tx, rx) = std::sync::mpsc::channel::<StreamEvent>();
    let auth_header = format!("Bearer {}", endpoint.api_key);
    let raw_api_key = endpoint.api_key.clone();
    let request_url = url.clone();
    std::thread::spawn(move || {
        let agent = crate::http::agent_stream();
        let mut req = agent
            .post(&request_url)
            .header("Content-Type", "application/json")
            .header("Authorization", &auth_header)
            .header("api-key", &raw_api_key);
        if request_url.contains("opencode.ai") {
            let sid = format!(
                "ses_{:x}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            );
            req = req
                .header("user-agent", "opencode/1.19.0 ai-sdk/provider-utils/4.0.23")
                .header("x-opencode-client", "cli")
                .header("x-opencode-session", &sid)
                .header("x-opencode-session-id", &sid);
        }
        let response = req.send(body_str.as_str());
        let mut response = match response {
            Ok(response) => response,
            Err(err) => {
                let _ = tx.send(StreamEvent::Failed(format!(
                    "Upstream request failed: {}",
                    err
                )));
                return;
            }
        };
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            let retry_after = retry_after_marker(&response);
            let body = response.body_mut().read_to_string().unwrap_or_default();
            let snippet: String = body.trim().chars().take(400).collect();
            let _ = tx.send(StreamEvent::Failed(format!(
                "Upstream HTTP {}: {}{}",
                status, snippet, retry_after
            )));
            return;
        }
        let reader = BufReader::new(response.body_mut().as_reader());
        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if tx.send(StreamEvent::Line(line)).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = tx.send(StreamEvent::Failed(format!("Stream read error: {}", err)));
                    return;
                }
            }
        }
        let _ = tx.send(StreamEvent::End);
    });

    let mut content = String::new();
    let mut reasoning = String::new();
    let mut message_signature: Option<String> = None;
    let mut tool_calls_map: BTreeMap<usize, ToolCall> = BTreeMap::new();
    let mut usage = TokenUsage::default();
    let mut raw_error_lines = Vec::new();
    let mut finish_reason: Option<String> = None;
    let mut stream_hold_buf = String::new();
    let mut in_inline_tool_block = false;
    // Set when the peer killed the socket after some tokens had already streamed: the partial
    // answer is still valid, so the turn is not failed — it is flagged instead.
    let mut truncated_err: Option<String> = None;
    const INLINE_TOOL_OPEN_TAGS: &[&str] = &[
        "<｜DSML｜",
        "<|DSML|",
        "<｜tool",
        "<|tool_calls_section_begin|>",
        "<|tool_call_begin|>",
        "<minimax:tool_call",
        "<invoke ",
        "<tool_call>",
        "<function=",
    ];
    loop {
        if crate::is_interrupted() {
            return Err("Operation cancelled by the user (Esc / Ctrl+C).".to_string());
        }
        let line = match rx.recv_timeout(std::time::Duration::from_millis(150)) {
            Ok(StreamEvent::Line(line)) => line,
            Ok(StreamEvent::Failed(err)) => {
                if is_stream_truncation(&err)
                    && (!content.is_empty() || !reasoning.is_empty() || !tool_calls_map.is_empty())
                {
                    crate::hud::set_spinner_label(&format!(
                        "⚠ {} · {}",
                        crate::config::tr_en("akış kesildi", "stream cut off"),
                        crate::config::tr_en("kısmi yanıt korundu", "kept partial answer")
                    ));
                    truncated_err = Some(err);
                    break;
                }
                return Err(err);
            }
            Ok(StreamEvent::End) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with("data:") {
            if raw_error_lines.len() < 12 {
                raw_error_lines.push(trimmed.to_string());
            }
            continue;
        }

        let data_str = trimmed.trim_start_matches("data:").trim();
        if data_str == "[DONE]" {
            break;
        }

        let parsed: Value = match serde_json::from_str(data_str) {
            Ok(v) => v,
            Err(_) => continue,
        };

        if let Some(err) = parsed.get("error") {
            return Err(format!("Upstream API error: {}", err));
        }

        if let Some(u) = parsed.get("usage") {
            usage.prompt_tokens = u
                .get("prompt_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(usage.prompt_tokens);
            usage.completion_tokens = u
                .get("completion_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(usage.completion_tokens);
            usage.total_tokens = u
                .get("total_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(usage.total_tokens);
        }

        let Some(choice) = parsed.get("choices").and_then(|c| c.get(0)) else {
            continue;
        };
        if let Some(fr) = choice.get("finish_reason").and_then(|v| v.as_str()) {
            if !fr.is_empty() {
                finish_reason = Some(fr.to_string());
            }
        }
        let delta = choice
            .get("delta")
            .or_else(|| choice.get("message"))
            .unwrap_or(&Value::Null);
        if ttft_ms == 0
            && (delta.get("content").is_some()
                || delta.get("reasoning_content").is_some()
                || delta.get("thinking").is_some()
                || delta.get("tool_calls").is_some())
        {
            ttft_ms = start.elapsed().as_millis();
        }

        if let Some(sig) = delta.get("thought_signature").and_then(|v| v.as_str()) {
            if !sig.is_empty() {
                message_signature = Some(sig.to_string());
            }
        }
        if let Some(think) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("thinking"))
            .and_then(|v| v.as_str())
        {
            if !think.is_empty() {
                reasoning.push_str(think);
                on_thinking(think);
            }
        }

        if let Some(txt) = delta.get("content").and_then(|v| v.as_str()) {
            if !txt.is_empty() {
                content.push_str(txt);
                if !in_inline_tool_block {
                    stream_hold_buf.push_str(txt);
                    if let Some(tag_idx) = INLINE_TOOL_OPEN_TAGS
                        .iter()
                        .filter_map(|t| stream_hold_buf.find(t))
                        .min()
                    {
                        let before = stream_hold_buf[..tag_idx].trim_end();
                        if !before.is_empty() {
                            on_content(before);
                        }
                        stream_hold_buf.clear();
                        in_inline_tool_block = true;
                        crate::hud::notify_tool_call_streaming("", content.len());
                    } else {
                        // Hold back any trailing `<...` suffix that could still complete into
                        // one of `INLINE_TOOL_OPEN_TAGS` on the next SSE chunk.
                        let hold_from = stream_hold_buf
                            .rfind('<')
                            .filter(|&lt_pos| {
                                let tail = &stream_hold_buf[lt_pos..];
                                INLINE_TOOL_OPEN_TAGS
                                    .iter()
                                    .any(|tag| tag.starts_with(tail))
                            })
                            .unwrap_or(stream_hold_buf.len());
                        if hold_from > 0 {
                            on_content(&stream_hold_buf[..hold_from]);
                            stream_hold_buf.drain(..hold_from);
                        }
                    }
                } else {
                    crate::hud::notify_tool_call_streaming("", content.len());
                }
            }
        }

        if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
            if accumulate_tool_call_deltas(&mut tool_calls_map, tcs, endpoint.is_local()) {
                break;
            }
        }
    }
    if !in_inline_tool_block && !stream_hold_buf.is_empty() {
        on_content(&stream_hold_buf);
        stream_hold_buf.clear();
    }

    if content.is_empty() && reasoning.is_empty() && tool_calls_map.is_empty() {
        if let Some(err) = truncated_err {
            return Err(format!(
                "{} ({err}) — {}",
                crate::config::tr_en(
                    "Akış hiç çıktı üretmeden kesildi",
                    "Stream cut before producing any output"
                ),
                crate::config::tr_en(
                    "sağlayıcı bağlantıyı yanıt ortasında kapattı. Tekrar deneyin; sürerse ağ (Wi-Fi/VPN) ve sunucu tarafındaki köprüyü kontrol edin.",
                    "the provider closed the connection mid-response. Retry; if it persists check the network (Wi-Fi/VPN) and the bridge on the server."
                )
            ));
        }
    }

    if content.is_empty()
        && reasoning.is_empty()
        && tool_calls_map.is_empty()
        && !raw_error_lines.is_empty()
    {
        return Err(format!(
            "Upstream request failed: {}",
            raw_error_lines.join(" ")
        ));
    }

    let mut tool_calls: Vec<ToolCall> = tool_calls_map.into_values().collect();
    if tool_calls.is_empty() && !content.is_empty() {
        let recovered = recover_inline_tool_calls(&content);
        if !recovered.is_empty() {
            tool_calls = recovered;
            content = strip_recovered_tool_markup(&content);
        }
    }
    if tool_calls.is_empty() && !reasoning.is_empty() {
        let recovered_from_think = recover_inline_tool_calls(&reasoning);
        if !recovered_from_think.is_empty() {
            tool_calls = recovered_from_think;
            reasoning = strip_recovered_tool_markup(&reasoning);
        }
    }

    if message_signature.is_none() {
        if let Some(first_sig) = tool_calls.first().and_then(|t| t.thought_signature.clone()) {
            message_signature = Some(first_sig);
        }
    }

    let message = ChatMessage {
        role: "assistant".to_string(),
        content: if content.is_empty() {
            None
        } else {
            Some(content)
        },
        tool_calls: if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        },
        tool_call_id: None,
        name: None,
        thought_signature: message_signature,
        reasoning_content: if reasoning.is_empty() {
            None
        } else {
            Some(reasoning)
        },
    };

    Ok(CompletionResult {
        message,
        usage,
        elapsed_ms: start.elapsed().as_millis(),
        ttft_ms,
        finish_reason,
    })
}

/// A local model in a repetition loop streamed 37.8 KB of `"kind":"durum"` into one `memory`
/// call, about 13 minutes of decoding. Past this size a local call's arguments are checked for
/// such a loop; legitimate large `write` bodies are not periodic and stream on.
const LOCAL_TOOL_ARGS_LOOP_CHECK_BYTES: usize = 16 * 1024;
/// The loop check reruns only when the arguments grow across a multiple of this.
const LOCAL_TOOL_ARGS_LOOP_CHECK_STEP: usize = 1024;
/// Window at the end of the arguments that must be periodic to count as a loop.
const LOOP_TAIL_BYTES: usize = 4096;
const LOOP_MAX_PERIOD: usize = 256;
/// Hard per-call ceiling for local endpoints, whatever the content.
const MAX_LOCAL_TOOL_ARGS_BYTES: usize = 512 * 1024;

/// True when `tail` repeats with some period in `1..=LOOP_MAX_PERIOD`, allowing up to 2%
/// mismatched bytes so a loop that bumps a counter still counts.
fn is_degenerate_repetition(tail: &[u8]) -> bool {
    (1..=LOOP_MAX_PERIOD.min(tail.len() / 2)).any(|p| {
        let compared = tail.len() - p;
        let budget = compared / 50;
        let mut mismatches = 0;
        for (a, b) in tail.iter().zip(&tail[p..]) {
            if a != b {
                mismatches += 1;
                if mismatches > budget {
                    return false;
                }
            }
        }
        true
    })
}

/// Max parallel tool calls accepted in a single assistant turn from a local endpoint.
/// Matches `LOCAL_READ_BUDGET` (8) so multi-file refactors can read or edit up to 8 files
/// in one turn without splitting into extra round trips, while still cutting runaway spam.
const MAX_LOCAL_PARALLEL_TOOL_CALLS: usize = 8;

/// Merges one SSE `delta.tool_calls` array into `tool_calls_map`. Returns true when the stream
/// should stop: for local endpoints a 9th parallel call (`idx >= MAX_LOCAL_PARALLEL_TOOL_CALLS`),
/// or one call's arguments either looping (see `is_degenerate_repetition`) or passing
/// `MAX_LOCAL_TOOL_ARGS_BYTES`; the cut call is kept so the tool layer rejects it as malformed.
/// For any endpoint, a later call byte-identical to an earlier one is dropped and stops the stream.
fn accumulate_tool_call_deltas(
    tool_calls_map: &mut BTreeMap<usize, ToolCall>,
    tcs: &[Value],
    is_local: bool,
) -> bool {
    for tc in tcs {
        let idx = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        if is_local && idx >= MAX_LOCAL_PARALLEL_TOOL_CALLS {
            return true;
        }
        let entry = tool_calls_map.entry(idx).or_insert_with(|| ToolCall {
            id: format!("call_{}", idx),
            call_type: "function".to_string(),
            function: ToolFunction {
                name: String::new(),
                arguments: String::new(),
            },
            thought_signature: None,
        });

        if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
            if !id.is_empty() {
                entry.id = id.to_string();
            }
        }
        if let Some(sig) = tc.get("thought_signature").and_then(|v| v.as_str()) {
            if !sig.is_empty() {
                entry.thought_signature = Some(sig.to_string());
            }
        }
        let prev_len = entry.function.arguments.len();
        if let Some(func) = tc.get("function") {
            if let Some(n) = func.get("name").and_then(|v| v.as_str()) {
                entry.function.name.push_str(n);
            }
            if let Some(a) = func.get("arguments").and_then(|v| v.as_str()) {
                entry.function.arguments.push_str(a);
            }
        }
        let cur = &tool_calls_map[&idx].function;
        crate::hud::notify_tool_call_streaming_args(&cur.name, &cur.arguments, cur.arguments.len());
        let len = cur.arguments.len();
        if is_local
            && (len > MAX_LOCAL_TOOL_ARGS_BYTES
                || (len > LOCAL_TOOL_ARGS_LOOP_CHECK_BYTES
                    && len / LOCAL_TOOL_ARGS_LOOP_CHECK_STEP
                        != prev_len / LOCAL_TOOL_ARGS_LOOP_CHECK_STEP
                    && is_degenerate_repetition(
                        &cur.arguments.as_bytes()[len - LOOP_TAIL_BYTES..],
                    )))
        {
            return true;
        }

        if idx > 0 && cur.arguments.len() >= 12 {
            // Only treat as a duplicate when the full argument JSON is byte-identical.
            // Prefix/path heuristics produced false positives during streaming (partial
            // args) and for parallel reads of the same file with different line ranges.
            let is_dup = tool_calls_map.range(..idx).any(|(_, other)| {
                other.function.name == cur.name && other.function.arguments == cur.arguments
            });
            if is_dup {
                tool_calls_map.remove(&idx);
                return true;
            }
        }
    }
    false
}

pub(crate) fn strip_recovered_tool_markup(text: &str) -> String {
    let mut out = text.to_string();
    for (open, close) in [
        ("<minimax:tool_call>", "</minimax:tool_call>"),
        ("<tool_call>", "</tool_call>"),
        ("<function=", "</function>"),
        ("<invoke ", "</invoke>"),
        ("<|tool_calls_section_begin|>", "<|tool_calls_section_end|>"),
        ("<|tool_call_begin|>", "<|tool_call_end|>"),
        ("<｜DSML｜function_calls>", "</｜DSML｜function_calls>"),
        ("<|DSML|function_calls>", "</|DSML|function_calls>"),
        ("<｜DSML｜ calls>", "</｜DSML｜ calls>"),
        ("<|DSML| calls>", "</|DSML| calls>"),
        ("<｜DSML｜calls>", "</｜DSML｜calls>"),
        ("<|DSML|calls>", "</|DSML|calls>"),
        ("<｜DSML｜ invoke", "</｜DSML｜ invoke>"),
        ("<|DSML| invoke", "</|DSML| invoke>"),
        ("<｜DSML｜invoke", "</｜DSML｜invoke>"),
        ("<|DSML|invoke", "</|DSML|invoke>"),
    ] {
        while let Some(s) = out.find(open) {
            if let Some(e) = out[s..].find(close) {
                let end_idx = s + e + close.len();
                out.replace_range(s..end_idx, "");
            } else {
                out.replace_range(s..out.len(), "");
                break;
            }
        }
    }
    let trimmed = out.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return String::new();
    }
    trimmed.to_string()
}

pub(crate) fn recover_inline_tool_calls(text: &str) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    let valid_names = [
        "read",
        "edit",
        "write",
        "bash",
        "search",
        "glob",
        "find_files",
        "list_files",
        "file_glob",
        "memory",
        "skill",
        "web",
        "subagent",
        "spawn_submodels",
        "task",
        "lsp",
        "mcp",
    ];
    let mut search_from = 0;
    while let Some(start) = text[search_from..].find("<tool_call>") {
        let abs_start = search_from + start + "<tool_call>".len();
        if let Some(end) = text[abs_start..].find("</tool_call>") {
            let inner = text[abs_start..abs_start + end].trim();
            if let Some(tc) = parse_candidate_tool_json(inner, calls.len(), &valid_names) {
                calls.push(tc);
            } else if inner.contains("<arg_key>") {
                if let Some(glm_tc) = parse_glm_tool_call(inner, calls.len(), &valid_names) {
                    calls.push(glm_tc);
                }
            } else {
                calls.extend(parse_xml_tagged_tool_calls(inner, &valid_names));
            }
            search_from = abs_start + end + "</tool_call>".len();
        } else {
            break;
        }
    }
    if !calls.is_empty() {
        return calls;
    }
    if text.contains("<function=") && text.contains("</function>") {
        let xml_calls = parse_xml_tagged_tool_calls(text, &valid_names);
        if !xml_calls.is_empty() {
            return xml_calls;
        }
    }
    if text.contains("DSML") && text.contains("invoke") {
        let dsml_calls = parse_dsml_tool_calls(text, &valid_names);
        if !dsml_calls.is_empty() {
            return dsml_calls;
        }
    }
    if text.contains("<invoke ") && text.contains("</invoke>") {
        let inv_calls = parse_invoke_xml_tool_calls(text, &valid_names);
        if !inv_calls.is_empty() {
            return inv_calls;
        }
    }
    if text.contains("<|tool_call_begin|>") && text.contains("<|tool_call_end|>") {
        let kimi_calls = parse_kimi_tool_calls(text, &valid_names);
        if !kimi_calls.is_empty() {
            return kimi_calls;
        }
    }
    let mut fence_from = 0;
    while let Some(fstart) = text[fence_from..].find("```") {
        let after_ticks = fence_from + fstart + 3;
        let Some(nl) = text[after_ticks..].find('\n') else {
            break;
        };
        let body_start = after_ticks + nl + 1;
        let Some(fend) = text[body_start..].find("```") else {
            break;
        };
        let block = text[body_start..body_start + fend].trim();
        if let Some(tc) = parse_candidate_tool_json(block, calls.len(), &valid_names) {
            calls.push(tc);
        }
        fence_from = body_start + fend + 3;
    }
    if !calls.is_empty() {
        return calls;
    }

    let trimmed = text.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        if let Some(tc) = parse_candidate_tool_json(trimmed, 0, &valid_names) {
            calls.push(tc);
        }
    }
    if !calls.is_empty() {
        return calls;
    }

    // Aider-style `<<<<<<< SEARCH ... ======= ... >>>>>>> REPLACE` fallback recovery
    // Rescues local models (Qwen, Gemma, Llama, DeepSeek) & BYOK endpoints when they emit raw diff blocks
    if text.contains("<<<<<<< SEARCH") && text.contains(">>>>>>> REPLACE") {
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0usize;
        let mut current_file = String::new();
        while i < lines.len() {
            let line_trim = lines[i].trim();
            if line_trim.starts_with("<<<<<<< SEARCH") {
                // Look backwards 1-3 lines for file path header if needed
                let mut look = i;
                while look > 0 && i - look <= 3 {
                    look -= 1;
                    let cand = lines[look]
                        .trim()
                        .trim_matches('`')
                        .trim_matches('*')
                        .trim_start_matches('#')
                        .trim();
                    if !cand.is_empty()
                        && !cand.starts_with("```")
                        && (cand.contains('/') || cand.contains('.'))
                        && !cand.contains(' ')
                    {
                        current_file = cand.to_string();
                        break;
                    }
                }
                i += 1;
                let mut old_lines = Vec::new();
                while i < lines.len() && !lines[i].trim().starts_with("=======") {
                    old_lines.push(lines[i]);
                    i += 1;
                }
                if i < lines.len() && lines[i].trim().starts_with("=======") {
                    i += 1;
                    let mut new_lines = Vec::new();
                    while i < lines.len() && !lines[i].trim().starts_with(">>>>>>> REPLACE") {
                        new_lines.push(lines[i]);
                        i += 1;
                    }
                    if i < lines.len() && !current_file.is_empty() {
                        let args_obj = json!({
                            "path": current_file,
                            "old_text": old_lines.join("\n"),
                            "new_text": new_lines.join("\n")
                        });
                        calls.push(ToolCall {
                            id: format!("aider_sr_{}", calls.len()),
                            call_type: "function".to_string(),
                            function: ToolFunction {
                                name: "edit".to_string(),
                                arguments: args_obj.to_string(),
                            },
                            thought_signature: None,
                        });
                    }
                }
            }
            i += 1;
        }
    }

    calls
}

pub(crate) fn repair_unescaped_json_newlines(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    let mut in_str = false;
    let mut esc = false;
    for ch in raw.chars() {
        if esc {
            out.push(ch);
            esc = false;
            continue;
        }
        if ch == '\\' && in_str {
            out.push(ch);
            esc = true;
            continue;
        }
        if ch == '"' {
            in_str = !in_str;
            out.push(ch);
            continue;
        }
        if in_str && ch == '\n' {
            out.push_str("\\n");
        } else if in_str && ch == '\r' {
            out.push_str("\\r");
        } else if in_str && ch == '\t' {
            out.push_str("\\t");
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn parse_candidate_tool_json(
    raw: &str,
    idx: usize,
    valid_names: &[&str],
) -> Option<ToolCall> {
    let val: Value = serde_json::from_str(raw)
        .or_else(|_| serde_json::from_str(&repair_unescaped_json_newlines(raw)))
        .ok()?;
    let name = val
        .get("name")
        .or_else(|| val.get("tool"))
        .or_else(|| val.get("function"))
        .and_then(|v| v.as_str())?;
    if !valid_names.contains(&name) {
        return None;
    }
    let args_val = val
        .get("arguments")
        .or_else(|| val.get("parameters"))
        .or_else(|| val.get("args"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let args_str = if let Some(s) = args_val.as_str() {
        s.to_string()
    } else {
        serde_json::to_string(&args_val).ok()?
    };

    Some(ToolCall {
        id: format!("local_call_{}", idx),
        call_type: "function".to_string(),
        function: ToolFunction {
            name: name.to_string(),
            arguments: args_str,
        },
        thought_signature: None,
    })
}

pub(crate) fn parse_xml_tagged_tool_calls(text: &str, valid_names: &[&str]) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    let mut search_from = 0usize;
    while let Some(fn_start) = text[search_from..].find("<function=") {
        let name_start = search_from + fn_start + "<function=".len();
        let Some(gt_rel) = text[name_start..].find('>') else {
            break;
        };
        let raw_name = text[name_start..name_start + gt_rel]
            .trim()
            .trim_matches('"')
            .trim_matches('\'');
        let body_start = name_start + gt_rel + 1;
        let Some(fn_end_rel) = text[body_start..].find("</function>") else {
            break;
        };
        let fn_body = &text[body_start..body_start + fn_end_rel];
        search_from = body_start + fn_end_rel + "</function>".len();

        if !valid_names.contains(&raw_name) {
            continue;
        }
        let mut params = serde_json::Map::new();
        let mut p_from = 0usize;
        while let Some(p_start) = fn_body[p_from..].find("<parameter=") {
            let k_start = p_from + p_start + "<parameter=".len();
            let Some(k_gt) = fn_body[k_start..].find('>') else {
                break;
            };
            let param_key = fn_body[k_start..k_start + k_gt]
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            let v_start = k_start + k_gt + 1;
            let Some(p_end) = fn_body[v_start..].find("</parameter>") else {
                break;
            };
            let raw_val = &fn_body[v_start..v_start + p_end];
            let clean_val = raw_val
                .strip_prefix('\n')
                .unwrap_or(raw_val)
                .strip_suffix('\n')
                .unwrap_or(raw_val.strip_prefix('\n').unwrap_or(raw_val));
            if matches!(param_key, "start_line" | "end_line" | "timeout_sec") {
                if let Ok(n) = clean_val.trim().parse::<u64>() {
                    params.insert(param_key.to_string(), json!(n));
                } else {
                    params.insert(param_key.to_string(), json!(clean_val));
                }
            } else {
                params.insert(param_key.to_string(), json!(clean_val));
            }
            p_from = v_start + p_end + "</parameter>".len();
        }
        if !params.is_empty() {
            calls.push(ToolCall {
                id: format!("xml_call_{}", calls.len()),
                call_type: "function".to_string(),
                function: ToolFunction {
                    name: raw_name.to_string(),
                    arguments: Value::Object(params).to_string(),
                },
                thought_signature: None,
            });
        }
    }
    calls
}

/// Parses DeepSeek V4 / V3.2 native `<｜DSML｜invoke name="...">` (or ASCII `<|DSML|invoke name="...">`)
/// tool-call blocks when an upstream gateway forwards them inside `content` instead of `tool_calls`.
pub(crate) fn parse_dsml_tool_calls(text: &str, valid_names: &[&str]) -> Vec<ToolCall> {
    let norm = text
        .replace("｜", "|")
        .replace("<|DSML| ", "<|DSML|")
        .replace("</|DSML| ", "</|DSML|");
    let mut calls = Vec::new();
    let mut search_from = 0usize;
    while let Some(inv_rel) = norm[search_from..].find("<|DSML|invoke") {
        let inv_start = search_from + inv_rel + "<|DSML|invoke".len();
        let Some(gt_rel) = norm[inv_start..].find('>') else {
            break;
        };
        let header = &norm[inv_start..inv_start + gt_rel];
        let raw_name = header
            .split("name=")
            .nth(1)
            .map(|s| {
                let s = s.trim();
                let quote = s.chars().next().unwrap_or('"');
                if quote == '"' || quote == '\'' {
                    s[1..].split(quote).next().unwrap_or("")
                } else {
                    s.split_whitespace().next().unwrap_or("")
                }
            })
            .unwrap_or("")
            .trim();
        let body_start = inv_start + gt_rel + 1;
        let Some(inv_end_rel) = norm[body_start..].find("</|DSML|invoke>") else {
            break;
        };
        let inv_body = &norm[body_start..body_start + inv_end_rel];
        search_from = body_start + inv_end_rel + "</|DSML|invoke>".len();

        if !valid_names.contains(&raw_name) {
            continue;
        }
        let mut params = serde_json::Map::new();
        let mut p_from = 0usize;
        while let Some(p_rel) = inv_body[p_from..].find("<|DSML|parameter") {
            let p_hdr_start = p_from + p_rel + "<|DSML|parameter".len();
            let Some(p_gt) = inv_body[p_hdr_start..].find('>') else {
                break;
            };
            let p_hdr = &inv_body[p_hdr_start..p_hdr_start + p_gt];
            let param_key = p_hdr
                .split("name=")
                .nth(1)
                .map(|s| {
                    let s = s.trim();
                    let quote = s.chars().next().unwrap_or('"');
                    if quote == '"' || quote == '\'' {
                        s[1..].split(quote).next().unwrap_or("")
                    } else {
                        s.split_whitespace().next().unwrap_or("")
                    }
                })
                .unwrap_or("")
                .trim();
            let v_start = p_hdr_start + p_gt + 1;
            let Some(p_end) = inv_body[v_start..].find("</|DSML|parameter>") else {
                break;
            };
            let raw_val = &inv_body[v_start..v_start + p_end];
            if !param_key.is_empty() {
                if matches!(
                    param_key,
                    "start_line" | "end_line" | "timeout_sec" | "limit" | "context"
                ) {
                    if let Ok(n) = raw_val.trim().parse::<u64>() {
                        params.insert(param_key.to_string(), json!(n));
                    } else {
                        params.insert(param_key.to_string(), json!(raw_val));
                    }
                } else if matches!(param_key, "background" | "hidden") {
                    if let Ok(b) = raw_val.trim().parse::<bool>() {
                        params.insert(param_key.to_string(), json!(b));
                    } else {
                        params.insert(param_key.to_string(), json!(raw_val));
                    }
                } else {
                    params.insert(param_key.to_string(), json!(raw_val));
                }
            }
            p_from = v_start + p_end + "</|DSML|parameter>".len();
        }
        calls.push(ToolCall {
            id: format!("dsml_call_{}", calls.len()),
            call_type: "function".to_string(),
            function: ToolFunction {
                name: raw_name.to_string(),
                arguments: Value::Object(params).to_string(),
            },
            thought_signature: None,
        });
    }
    calls
}

/// Parses GLM-4 / GLM-5 `<tool_call>NAME\n<arg_key>K</arg_key><arg_value>V</arg_value></tool_call>`
/// inner body into a `ToolCall`.
pub(crate) fn parse_glm_tool_call(
    inner: &str,
    idx: usize,
    valid_names: &[&str],
) -> Option<ToolCall> {
    let key_pos = inner.find("<arg_key>")?;
    let raw_name = inner[..key_pos].trim();
    if !valid_names.contains(&raw_name) {
        return None;
    }
    let mut params = serde_json::Map::new();
    let mut p_from = key_pos;
    while let Some(k_rel) = inner[p_from..].find("<arg_key>") {
        let k_start = p_from + k_rel + "<arg_key>".len();
        let k_end = k_start + inner[k_start..].find("</arg_key>")?;
        let key = inner[k_start..k_end].trim();
        let v_tag = k_end + "</arg_key>".len();
        let v_rel = inner[v_tag..].find("<arg_value>")?;
        let v_start = v_tag + v_rel + "<arg_value>".len();
        let v_end = v_start + inner[v_start..].find("</arg_value>")?;
        let val_raw = inner[v_start..v_end]
            .strip_prefix('\n')
            .unwrap_or(&inner[v_start..v_end]);
        if matches!(
            key,
            "start_line" | "end_line" | "timeout_sec" | "limit" | "context"
        ) {
            if let Ok(n) = val_raw.trim().parse::<u64>() {
                params.insert(key.to_string(), json!(n));
            } else {
                params.insert(key.to_string(), json!(val_raw));
            }
        } else {
            params.insert(key.to_string(), json!(val_raw));
        }
        p_from = v_end + "</arg_value>".len();
    }
    Some(ToolCall {
        id: format!("glm_call_{}", idx),
        call_type: "function".to_string(),
        function: ToolFunction {
            name: raw_name.to_string(),
            arguments: Value::Object(params).to_string(),
        },
        thought_signature: None,
    })
}

/// Parses MiniMax / Anthropic XML `<invoke name="NAME"><parameter name="K">V</parameter></invoke>` blocks.
pub(crate) fn parse_invoke_xml_tool_calls(text: &str, valid_names: &[&str]) -> Vec<ToolCall> {
    let promoted = text
        .replace("<invoke ", "<|DSML|invoke ")
        .replace("</invoke>", "</|DSML|invoke>")
        .replace("<parameter ", "<|DSML|parameter ")
        .replace("</parameter>", "</|DSML|parameter>");
    parse_dsml_tool_calls(&promoted, valid_names)
}

/// Parses Kimi K2 `<|tool_call_begin|>functions.NAME:0<|tool_call_argument_begin|>{...}<|tool_call_end|>` blocks.
pub(crate) fn parse_kimi_tool_calls(text: &str, valid_names: &[&str]) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    let mut search_from = 0usize;
    while let Some(b_rel) = text[search_from..].find("<|tool_call_begin|>") {
        let b_start = search_from + b_rel + "<|tool_call_begin|>".len();
        let Some(arg_rel) = text[b_start..].find("<|tool_call_argument_begin|>") else {
            break;
        };
        let raw_hdr = text[b_start..b_start + arg_rel].trim();
        let no_prefix = raw_hdr.strip_prefix("functions.").unwrap_or(raw_hdr);
        let raw_name = no_prefix.split(':').next().unwrap_or(no_prefix).trim();
        let args_start = b_start + arg_rel + "<|tool_call_argument_begin|>".len();
        let Some(end_rel) = text[args_start..].find("<|tool_call_end|>") else {
            break;
        };
        let raw_args = text[args_start..args_start + end_rel].trim();
        search_from = args_start + end_rel + "<|tool_call_end|>".len();
        if !valid_names.contains(&raw_name) {
            continue;
        }
        calls.push(ToolCall {
            id: format!("kimi_call_{}", calls.len()),
            call_type: "function".to_string(),
            function: ToolFunction {
                name: raw_name.to_string(),
                arguments: if raw_args.is_empty() {
                    "{}".to_string()
                } else {
                    raw_args.to_string()
                },
            },
            thought_signature: None,
        });
    }
    calls
}

// ─────────────────────────────────────────────────────────────────────────────
// Native Anthropic Messages API (/v1/messages)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tool_call_delta_tests {
    use super::*;

    /// The session-1797071021 loop: one key repeated until the stream is cut.
    fn runaway_memory_args(size: usize) -> String {
        let mut args = String::from(r#"{"op":"remember","query":"x""#);
        while args.len() < size {
            args.push_str(r#","kind":"durum""#);
        }
        args.truncate(size);
        args
    }

    /// A `write` call whose content looks like real source: varied identifiers, numbers, prose.
    fn source_write_args(size: usize) -> String {
        const WORDS: [&str; 7] = [
            "parse", "cache", "index", "token", "batch", "retry", "frame",
        ];
        let mut args = String::from(r#"{"path":"src/gen.rs","content":""#);
        let mut i = 0usize;
        while args.len() < size {
            let w = WORDS[i % WORDS.len()];
            let v = WORDS[(i * 3 + 1) % WORDS.len()];
            args.push_str(&format!(
                "/// {w}s the {v} for slot {i}.\\nfn {w}_{i}(x: u32) -> u32 {{ x * {} + {} }}\\n",
                i * 7 % 101,
                i ^ 0x5a
            ));
            i += 1;
        }
        args.truncate(size);
        args
    }

    /// Streams `args` as one `write`/`memory` call in 64-byte deltas, as llama-server does, and
    /// returns whether the stream was stopped plus the accumulated calls.
    fn stream_args(args: &str, is_local: bool) -> (bool, BTreeMap<usize, ToolCall>) {
        let mut map = BTreeMap::new();
        let head = [json!({"index": 0, "id": "c0", "function": {"name": "tool", "arguments": ""}})];
        assert!(!accumulate_tool_call_deltas(&mut map, &head, is_local));
        for chunk in args.as_bytes().chunks(64) {
            let piece = std::str::from_utf8(chunk).unwrap();
            let delta = [json!({"index": 0, "function": {"arguments": piece}})];
            if accumulate_tool_call_deltas(&mut map, &delta, is_local) {
                return (true, map);
            }
        }
        (false, map)
    }

    #[test]
    fn local_repetition_loop_is_cut_and_kept_for_rejection() {
        let (stopped, map) = stream_args(&runaway_memory_args(20 * 1024), true);
        assert!(
            stopped,
            "a 20 KiB local repetition loop must stop the stream"
        );
        let args = &map[&0].function.arguments;
        assert!(args.len() > LOCAL_TOOL_ARGS_LOOP_CHECK_BYTES && args.len() < 20 * 1024);
        assert!(
            crate::tools::search::parse_args_resilient(args).is_err(),
            "the truncated call must reach the tool layer as malformed"
        );
    }

    #[test]
    fn large_local_write_payload_streams_in_full() {
        let args = source_write_args(100 * 1024);
        let (stopped, map) = stream_args(&args, true);
        assert!(!stopped, "varied 100 KiB source must not look like a loop");
        assert_eq!(map[&0].function.arguments, args);
    }

    #[test]
    fn cloud_repetition_is_not_cut() {
        let (stopped, map) = stream_args(&runaway_memory_args(20 * 1024), false);
        assert!(!stopped, "cloud endpoints are not capped");
        assert_eq!(map[&0].function.arguments.len(), 20 * 1024);
    }

    #[test]
    fn local_args_past_the_hard_ceiling_are_cut() {
        let (stopped, map) = stream_args(&source_write_args(600 * 1024), true);
        assert!(stopped);
        let len = map[&0].function.arguments.len();
        assert!(len > MAX_LOCAL_TOOL_ARGS_BYTES && len < 600 * 1024, "{len}");
    }

    #[test]
    fn local_parallel_tool_calls_allow_up_to_eight_and_cut_ninth() {
        let mut map = BTreeMap::new();
        for idx in 0..MAX_LOCAL_PARALLEL_TOOL_CALLS {
            let delta = [json!({
                "index": idx,
                "id": format!("c{idx}"),
                "function": {"name": "read", "arguments": format!("{{\"path\":\"f{idx}.py\"}}")}
            })];
            assert!(
                !accumulate_tool_call_deltas(&mut map, &delta, true),
                "local call #{idx} should be accepted"
            );
        }
        assert_eq!(map.len(), MAX_LOCAL_PARALLEL_TOOL_CALLS);
        let ninth = [json!({
            "index": MAX_LOCAL_PARALLEL_TOOL_CALLS,
            "id": "c8",
            "function": {"name": "read", "arguments": "{\"path\":\"f8.py\"}"}
        })];
        assert!(
            accumulate_tool_call_deltas(&mut map, &ninth, true),
            "9th parallel local call must stop the stream"
        );
    }
}

#[cfg(test)]
mod adaptive_reasoning_tests {
    use super::*;

    #[test]
    fn adaptive_reasoning_effort_skips_local_endpoints() {
        let local_ep = ModelEndpoint {
            key: "local".to_string(),
            model: "o3-local-sim".to_string(),
            base_url: "http://127.0.0.1:8000/v1".to_string(),
            api_key: String::new(),
            label: "local".to_string(),
            is_local_flag: true,
            has_quota_pool: false,
            configured_context_window: Some(32768),
        };
        let mut p_local = json!({});
        apply_adaptive_reasoning_effort(&mut p_local, &local_ep, "medium");
        assert!(p_local.get("reasoning_effort").is_none());

        let cloud_ep = ModelEndpoint {
            key: "cloud".to_string(),
            model: "o3-mini".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            api_key: "sk-test".to_string(),
            label: "cloud".to_string(),
            is_local_flag: false,
            has_quota_pool: false,
            configured_context_window: Some(128000),
        };
        let mut p_cloud = json!({});
        apply_adaptive_reasoning_effort(&mut p_cloud, &cloud_ep, "high");
        assert_eq!(p_cloud["reasoning_effort"], "high");
    }
}

#[cfg(test)]
mod stream_truncation_tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    /// Drains the request before the test server replies.
    ///
    /// Closing a socket while request bytes are still unread makes the kernel answer with RST,
    /// and an RST throws away what already sits in the client's receive buffer — the delta the
    /// server had just written included. That race, not the truncation logic, made this module
    /// fail whenever the suite ran in parallel. Draining first closes with a clean FIN, so the
    /// mid-body cut stays deterministic.
    fn read_full_request(sock: &mut std::net::TcpStream) {
        let mut seen: Vec<u8> = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let Some(head_end) = seen.windows(4).position(|w| w == b"\r\n\r\n") else {
                match sock.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
                continue;
            };
            let head = String::from_utf8_lossy(&seen[..head_end]).to_ascii_lowercase();
            let want: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(0);
            if seen.len() >= head_end + 4 + want {
                return;
            }
            match sock.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
            }
        }
    }

    #[test]
    fn classifies_unexpected_eof_only() {
        assert!(is_stream_truncation("Stream read error: Peer disconnected"));
        assert!(is_stream_truncation(
            "Stream read error: Connection reset by peer (os error 54)"
        ));
        assert!(is_stream_truncation(
            "Stream read error: broken pipe (os error 32)"
        ));
        // An HTTP-level refusal is not a mid-stream cut: it must stay a hard error.
        assert!(!is_stream_truncation("Upstream HTTP 500: boom"));
        // Missing the `Stream read error` prefix means it never came from the body reader.
        assert!(!is_stream_truncation("Peer disconnected"));
    }

    /// The peer closes the socket after one delta and no terminal chunk. The partial answer
    /// must survive as `Ok`, because a valid fragment beats a hard failure.
    #[test]
    fn partial_answer_survives_a_dropped_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            read_full_request(&mut sock);
            let _ = sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                  Transfer-Encoding: chunked\r\n\r\n",
            );
            let chunk = b"data: {\"choices\":[{\"delta\":{\"content\":\"merhaba\"}}]}\n\n";
            let _ = sock.write_all(format!("{:x}\r\n", chunk.len()).as_bytes());
            let _ = sock.write_all(chunk);
            let _ = sock.write_all(b"\r\n");
            let _ = sock.flush();
            // No zero-length chunk: the connection dies mid-body.
            drop(sock);
        });

        let endpoint = ModelEndpoint {
            key: "test".to_string(),
            model: "test-model".to_string(),
            base_url: format!("http://{addr}/v1"),
            api_key: "k".to_string(),
            label: String::new(),
            is_local_flag: false,
            has_quota_pool: false,
            configured_context_window: None,
        };
        let messages = vec![ChatMessage {
            role: "user".to_string(),
            content: Some("hi".to_string()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            thought_signature: None,
            reasoning_content: None,
        }];
        let mut streamed = String::new();
        let result = stream_openai(
            &endpoint,
            &messages,
            &serde_json::json!([]),
            |_| {},
            |chunk| streamed.push_str(chunk),
        );
        server.join().unwrap();

        let ok = result.expect("a partial answer must not fail the turn");
        assert_eq!(ok.message.content.as_deref(), Some("merhaba"));
        assert_eq!(streamed, "merhaba");
    }

    /// Nothing streamed before the cut: that is a real failure and must say so explicitly.
    #[test]
    fn empty_truncated_stream_reports_actionable_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            read_full_request(&mut sock);
            let _ = sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                  Transfer-Encoding: chunked\r\n\r\n",
            );
            let _ = sock.flush();
            drop(sock);
        });

        let endpoint = ModelEndpoint {
            key: "test".to_string(),
            model: "test-model".to_string(),
            base_url: format!("http://{addr}/v1"),
            api_key: "k".to_string(),
            label: String::new(),
            is_local_flag: false,
            has_quota_pool: false,
            configured_context_window: None,
        };
        let result = stream_openai(&endpoint, &[], &serde_json::json!([]), |_| {}, |_| {});
        server.join().unwrap();

        let err = result.err().expect("an empty truncated stream must fail");
        assert!(
            err.contains("Peer disconnected") || err.contains("kesildi"),
            "unexpected error text: {err}"
        );
    }
}
