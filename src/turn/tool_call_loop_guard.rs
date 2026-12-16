//! OMP-compatible cross-turn tool-call loop guard.
//!
//! Ported from `oh-my-pi/packages/ai/src/utils/tool-call-loop-guard.ts`:
//! - detects repeated identical tool-call batches across consecutive turns;
//! - normalizes varying digit suffixes in prose/commands while keeping path-like tokens and
//!   pagination keys (`path`, `file`, `skip`, `offset`, `cursor`, …) verbatim;
//! - keys normalized repetition on repeated assistant narration too, so deliberate sweeps over
//!   distinct files/pages are not flagged;
//! - tracks consecutive turns whose every call resolved to no tool (`unresolved_tool_call`);
//! - defaults to threshold 5 and exempts idle polling tools like `wait`;
//! - keeps re-detecting past the threshold (a corrective redirect every turn) instead of firing
//!   only once.
//!
//! Spavn adaptations: there is no structured `noop` flag or `exemptionAlias` on spavn tool
//! results, so idle-poll detection uses known wait/no-pending result strings; the corrective is
//! injected as a user message rather than OMP's `custom` message role.

use serde_json::{Map, Value};
use std::collections::HashSet;

const RESULT_SUMMARY_LIMIT: usize = 200;
const ARGUMENT_SUMMARY_LIMIT: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoopDetectionKind {
    RepeatedToolCall,
    UnresolvedToolCall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepeatedToolCallDetection {
    pub kind: LoopDetectionKind,
    pub tool_name: String,
    pub count: usize,
    pub arguments_summary: String,
    pub result_summary: String,
}

/// One tool call plus the result it got in this assistant turn.
#[derive(Debug, Clone)]
pub(crate) struct LoopGuardCall {
    pub name: String,
    pub arguments: String,
    pub result: String,
    /// The call named no resolvable tool (nothing executed).
    pub unresolved: bool,
    /// An exempt polling call that found nothing to wait for / elapsed without state change.
    pub useless: bool,
}

impl LoopGuardCall {
    pub(crate) fn new(
        name: impl Into<String>,
        arguments: impl Into<String>,
        result: impl Into<String>,
    ) -> Self {
        let result = result.into();
        let unresolved = is_unresolved_result(&result);
        let useless = is_useless_poll_result(&result);
        Self {
            name: name.into(),
            arguments: arguments.into(),
            result,
            unresolved,
            useless,
        }
    }

    #[cfg(test)]
    pub(crate) fn unresolved(mut self) -> Self {
        self.unresolved = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn useless(mut self) -> Self {
        self.useless = true;
        self
    }
}

fn is_unresolved_result(result: &str) -> bool {
    let trimmed = result.trim_start();
    trimmed.starts_with("Unknown tool")
        || trimmed.starts_with("Tool not found")
        || trimmed.starts_with("unknown tool")
        || trimmed.starts_with("no such tool")
}

fn is_useless_poll_result(result: &str) -> bool {
    let lower = result.to_lowercase();
    lower.contains("wait limit reached")
        || lower.contains("wait timed out")
        || lower.contains("nothing to wait for")
        || lower.contains("no pending jobs")
}

#[derive(Debug, Clone)]
pub(crate) struct ToolCallLoopGuard {
    threshold: usize,
    exempt_tools: HashSet<String>,
    last_hash: Option<String>,
    count: usize,
    last_normalized_hash: Option<String>,
    last_assistant_text: Option<String>,
    unresolved_count: usize,
}

impl ToolCallLoopGuard {
    pub(crate) fn new(
        threshold: usize,
        exempt_tools: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            threshold: threshold.max(1),
            exempt_tools: exempt_tools.into_iter().map(Into::into).collect(),
            last_hash: None,
            count: 0,
            last_normalized_hash: None,
            last_assistant_text: None,
            unresolved_count: 0,
        }
    }

    pub(crate) fn omp_default() -> Self {
        // Matches OMP DEFAULT_TOOL_CALL_LOOP_EXEMPT_TOOLS = ["wait", "vibe_wait"].
        Self::new(5, ["wait", "vibe_wait"])
    }

    fn reset(&mut self) {
        self.last_hash = None;
        self.count = 0;
        self.last_normalized_hash = None;
        self.last_assistant_text = None;
        self.unresolved_count = 0;
    }

    fn is_exempt(&self, name: &str) -> bool {
        self.exempt_tools.contains(name.trim())
    }

    /// Records one completed assistant turn and returns a detection at/after the threshold.
    pub(crate) fn record_turn(
        &mut self,
        assistant_text: &str,
        calls: &[LoopGuardCall],
    ) -> Option<RepeatedToolCallDetection> {
        if calls.is_empty() {
            self.reset();
            return None;
        }

        // Unresolved streak: consecutive turns whose every call named no tool.
        if calls.iter().all(|c| c.unresolved) {
            self.unresolved_count += 1;
        } else {
            self.unresolved_count = 0;
        }

        // Exempt polling turns neither advance nor break a repetition chain, unless they did
        // real work. Only idle/exempt turns are transparent.
        if calls.iter().all(|c| self.is_exempt(&c.name)) {
            let idle = calls.iter().all(|c| c.useless);
            if !idle {
                self.reset();
            }
            return None;
        }

        let mut canonical: Vec<String> = calls
            .iter()
            .map(|c| {
                let args = parse_args(&c.arguments);
                let canon = canonicalize_value(&args);
                format!("{}:{}", c.name, canon)
            })
            .collect();
        canonical.sort();
        let turn_hash = canonical.join("||");

        let mut normalized: Vec<String> = calls
            .iter()
            .map(|c| {
                let args = parse_args(&c.arguments);
                let norm = normalize_value(&args, None);
                format!("{}:{}", c.name, norm)
            })
            .collect();
        normalized.sort();
        let normalized_hash = normalized.join("||");
        let assistant_norm = normalize_assistant_text(assistant_text);

        let normalized_repeat = !assistant_norm.is_empty()
            && self.last_normalized_hash.as_deref() == Some(normalized_hash.as_str())
            && self.last_assistant_text.as_deref() == Some(assistant_norm.as_str());

        if self.last_hash.as_deref() == Some(turn_hash.as_str()) || normalized_repeat {
            self.count += 1;
        } else {
            self.count = 1;
        }
        self.last_hash = Some(turn_hash);
        self.last_normalized_hash = (!assistant_norm.is_empty()).then_some(normalized_hash);
        self.last_assistant_text = (!assistant_norm.is_empty()).then_some(assistant_norm);

        if self.unresolved_count >= self.threshold {
            let report = calls.last().expect("non-empty calls");
            return Some(self.detection(
                LoopDetectionKind::UnresolvedToolCall,
                report,
                self.unresolved_count,
            ));
        }
        if self.count < self.threshold {
            return None;
        }
        let report = calls
            .iter()
            .find(|c| !(self.is_exempt(&c.name) && !c.useless))
            .unwrap_or(&calls[0]);
        Some(self.detection(LoopDetectionKind::RepeatedToolCall, report, self.count))
    }

    fn detection(
        &self,
        kind: LoopDetectionKind,
        report: &LoopGuardCall,
        count: usize,
    ) -> RepeatedToolCallDetection {
        let args = parse_args(&report.arguments);
        let compact_args = match &args {
            Value::Object(map) => {
                let canonical = canonicalize_value(&Value::Object(map.clone()));
                serde_json::to_string(&canonical).unwrap_or_else(|_| report.arguments.clone())
            }
            other => serde_json::to_string(other).unwrap_or_else(|_| report.arguments.clone()),
        };
        RepeatedToolCallDetection {
            kind,
            tool_name: report.name.clone(),
            count,
            arguments_summary: summarize_text(&compact_args, ARGUMENT_SUMMARY_LIMIT),
            result_summary: summarize_text(&report.result, RESULT_SUMMARY_LIMIT),
        }
    }
}

pub(crate) fn render_tool_call_loop_redirect(detection: &RepeatedToolCallDetection) -> String {
    let (what, advice) = match detection.kind {
        LoopDetectionKind::UnresolvedToolCall => (
            format!(
                "The `{}` tool calls in the last {} consecutive turns all named tools that do not exist.",
                detection.tool_name, detection.count
            ),
            "Stop calling non-existent tools. Use a real tool name or answer with your findings.",
        ),
        LoopDetectionKind::RepeatedToolCall => (
            format!(
                "The `{}` call pattern repeated for {} consecutive turns:\n`{}`\n\nLast result (truncated): `{}`",
                detection.tool_name,
                detection.count,
                detection.arguments_summary,
                detection.result_summary
            ),
            "NEVER repeat this call pattern this turn. Change the operation or choose a different tool. Summarize findings and yield if complete.",
        ),
    };
    format!(
        "[SPAVN TOOL-CALL LOOP REDIRECT — system-interrupt reason=tool_call_loop_detected]\n{what}\n\n{advice}"
    )
}

fn parse_args(raw: &str) -> Value {
    serde_json::from_str::<Value>(raw.trim())
        .unwrap_or_else(|_| Value::String(raw.trim().to_string()))
}

fn canonicalize_value(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_value).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                if key == "intent" || key == "__intent" {
                    continue;
                }
                out.insert(key.clone(), canonicalize_value(&map[key]));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn normalize_value(value: &Value, key: Option<&str>) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| normalize_value(item, key))
                .collect(),
        ),
        Value::String(text) => {
            let verbatim = key.is_some_and(verbatim_key);
            Value::String(if verbatim {
                text.clone()
            } else {
                normalize_string_digits(text)
            })
        }
        Value::Number(num) => {
            if key.is_some_and(verbatim_key) {
                Value::Number(num.clone())
            } else {
                Value::String("<number>".to_string())
            }
        }
        Value::Bool(_) | Value::Null => value.clone(),
        Value::Object(map) => {
            let mut out = Map::new();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for child_key in keys {
                if child_key == "intent" || child_key == "__intent" {
                    continue;
                }
                out.insert(
                    child_key.clone(),
                    normalize_value(&map[child_key], Some(child_key.as_str())),
                );
            }
            Value::Object(out)
        }
    }
}

fn snake_case(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    let mut prev_lower_or_digit = false;
    for ch in key.chars() {
        if ch.is_ascii_uppercase() && prev_lower_or_digit {
            out.push('_');
            out.push(ch.to_ascii_lowercase());
            prev_lower_or_digit = false;
        } else {
            out.push(ch.to_ascii_lowercase());
            prev_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        }
    }
    out
}

fn verbatim_key(key: &str) -> bool {
    let snake = snake_case(key);
    for token in snake.split(['_', '-']) {
        if matches!(
            token,
            "path"
                | "paths"
                | "file"
                | "files"
                | "filepath"
                | "filepaths"
                | "filename"
                | "filenames"
                | "dir"
                | "dirs"
                | "directory"
                | "directories"
                | "cwd"
                | "url"
                | "urls"
                | "uri"
                | "uris"
                | "skip"
                | "offset"
                | "limit"
                | "cursor"
                | "since"
                | "before"
                | "after"
                | "start"
                | "from"
                | "first"
                | "take"
        ) || token.starts_with("page")
        {
            return true;
        }
    }
    false
}

/// A whitespace-delimited token that names a distinct filesystem target.
fn path_like_token(token: &str) -> bool {
    if token.contains('/') || token.contains('\\') {
        return true;
    }
    if let Some((_, ext)) = token.rsplit_once('.') {
        if !ext.is_empty() && ext.len() <= 8 {
            return ext
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        }
    }
    false
}

/// Erases digits in prose-like strings while keeping path-like tokens verbatim.
fn normalize_string_digits(value: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut whitespace_buf = String::new();
    let mut token_buf = String::new();
    let flush_token = |token: &mut String, parts: &mut Vec<String>| {
        if token.is_empty() {
            return;
        }
        let token_ref = token.as_str();
        if path_like_token(token_ref) {
            parts.push(token.clone());
        } else {
            let mut normalized = String::with_capacity(token.len());
            let mut in_digits = false;
            for ch in token.chars() {
                if ch.is_ascii_digit() {
                    if !in_digits {
                        normalized.push_str("<n>");
                        in_digits = true;
                    }
                } else {
                    in_digits = false;
                    normalized.push(ch);
                }
            }
            parts.push(normalized);
        }
        token.clear();
    };
    for ch in value.chars() {
        if ch.is_whitespace() {
            flush_token(&mut token_buf, &mut parts);
            whitespace_buf.push(ch);
            parts.push(std::mem::take(&mut whitespace_buf));
        } else {
            token_buf.push(ch);
        }
    }
    flush_token(&mut token_buf, &mut parts);
    parts.concat()
}

fn normalize_assistant_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn summarize_text(text: &str, limit: usize) -> String {
    let compact = normalize_assistant_text(text);
    if compact.chars().count() <= limit {
        compact
    } else {
        let mut out: String = compact.chars().take(limit).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash(command: &str, result: Option<&str>) -> LoopGuardCall {
        LoopGuardCall {
            name: "bash".to_string(),
            arguments: serde_json::json!({ "command": command }).to_string(),
            result: result.unwrap_or_default().to_string(),
            unresolved: false,
            useless: false,
        }
    }

    #[test]
    fn detects_fifth_consecutive_identical_tool_call_with_omp_threshold() {
        let mut guard = ToolCallLoopGuard::omp_default();
        let call = LoopGuardCall::new(
            "bash",
            r#"{"timeout":120,"command":"pytest -q"}"#,
            "1263 passed, 4 skipped",
        );
        let mut detections = Vec::new();
        for _ in 0..5 {
            detections.push(guard.record_turn("", std::slice::from_ref(&call)));
        }
        assert!(detections[..4].iter().all(Option::is_none));
        let d = detections[4].as_ref().expect("fifth call detects");
        assert_eq!(d.kind, LoopDetectionKind::RepeatedToolCall);
        assert_eq!(d.tool_name, "bash");
        assert_eq!(d.count, 5);
        assert_eq!(d.result_summary, "1263 passed, 4 skipped");
        assert!(d.arguments_summary.contains(r#""command":"pytest -q""#));
    }

    #[test]
    fn detects_incrementing_echo_suffixes_when_assistant_text_repeats() {
        let mut guard = ToolCallLoopGuard::new(5, Vec::<String>::new());
        let mut last = None;
        for i in 0..5 {
            let call = bash(&format!("echo merge-live-{i}"), None);
            last = guard.record_turn("Merging the next live revision.", &[call]);
        }
        let d = last.expect("normalized repeat detects");
        assert_eq!(d.tool_name, "bash");
        assert_eq!(d.count, 5);
    }

    #[test]
    fn does_not_flag_distinct_paths_pages_or_changing_narration() {
        let mut guard = ToolCallLoopGuard::new(5, Vec::<String>::new());
        for i in 0..8 {
            let read = LoopGuardCall::new(
                "read",
                serde_json::json!({ "path": format!("src/file-{i}.ts") }).to_string(),
                "contents",
            );
            assert!(guard.record_turn("Reading.", &[read]).is_none());
        }
        for i in 370..378 {
            let grep = LoopGuardCall::new(
                "grep",
                serde_json::json!({ "pattern": "todo", "path": "src", "skip": i }).to_string(),
                "hits",
            );
            assert!(guard.record_turn("Next page.", &[grep]).is_none());
        }
        for i in 0..8 {
            let call = bash(&format!("echo merge-live-{i}"), None);
            assert!(guard
                .record_turn(&format!("Iteration {i}."), &[call])
                .is_none());
        }
    }

    #[test]
    fn resets_count_after_turn_without_tool_calls_and_on_different_call() {
        let mut guard = ToolCallLoopGuard::new(3, Vec::<String>::new());
        let drift = |i| bash(&format!("echo merge-live-{i}"), None);
        assert!(guard
            .record_turn("Continue checking the merge status.", &[drift(1)])
            .is_none());
        assert!(guard
            .record_turn("Continue checking the merge status.", &[])
            .is_none());
        assert!(guard
            .record_turn("Continue checking the merge status.", &[drift(2)])
            .is_none());
        assert!(guard
            .record_turn("Continue checking the merge status.", &[drift(3)])
            .is_none());
        assert!(guard
            .record_turn("Continue checking the merge status.", &[drift(4)])
            .is_some());

        let mut guard = ToolCallLoopGuard::new(3, Vec::<String>::new());
        let read = LoopGuardCall::new("read", r#"{"path":"src/index.ts"}"#, "file");
        let pytest = bash("pytest -q", None);
        assert!(guard
            .record_turn("", std::slice::from_ref(&pytest))
            .is_none());
        assert!(guard.record_turn("", std::slice::from_ref(&read)).is_none());
        assert!(guard
            .record_turn("", std::slice::from_ref(&pytest))
            .is_none());
    }

    #[test]
    fn keeps_redetecting_past_threshold_and_ignores_idle_exempt_polls() {
        let mut guard = ToolCallLoopGuard::new(2, ["wait"]);
        let todo = LoopGuardCall::new("todo", "{}", "");
        assert_eq!(guard.record_turn("", std::slice::from_ref(&todo)), None);
        let d = guard
            .record_turn("", std::slice::from_ref(&todo))
            .expect("count 2");
        assert_eq!(d.count, 2);
        let d = guard
            .record_turn("", std::slice::from_ref(&todo))
            .expect("count 3");
        assert_eq!(d.count, 3);

        let mut guard = ToolCallLoopGuard::new(2, ["wait"]);
        let pytest = bash("pytest -q", None);
        let wait = LoopGuardCall::new("wait", "{}", "Wait limit reached.").useless();
        let counts = [
            pytest.clone(),
            wait.clone(),
            pytest.clone(),
            wait.clone(),
            pytest.clone(),
        ]
        .iter()
        .map(|call| {
            guard
                .record_turn("", std::slice::from_ref(call))
                .map(|d| d.count)
        })
        .collect::<Vec<_>>();
        assert_eq!(counts, vec![None, None, Some(2), None, Some(3)]);
    }

    #[test]
    fn canonicalizes_key_order_and_skips_intent_fields() {
        let mut guard = ToolCallLoopGuard::new(2, Vec::<String>::new());
        let a = LoopGuardCall::new("read", r#"{"path":"a.ts","intent":"first"}"#, "");
        let b = LoopGuardCall::new("read", r#"{"intent":"second","path":"a.ts"}"#, "");
        assert!(guard.record_turn("", &[a]).is_none());
        let d = guard.record_turn("", &[b]).expect("same canonical call");
        assert_eq!(d.tool_name, "read");
        assert_eq!(d.count, 2);
    }

    #[test]
    fn counts_identical_multi_call_batches_and_ignores_reordered_difference() {
        let mut guard = ToolCallLoopGuard::new(3, Vec::<String>::new());
        let batch = || {
            vec![
                bash("echo a", Some("a")),
                LoopGuardCall::new("read", r#"{"path":"a.ts"}"#, "contents"),
            ]
        };
        assert!(guard.record_turn("", &batch()).is_none());
        assert!(guard.record_turn("", &batch()).is_none());
        let d = guard
            .record_turn("", &batch())
            .expect("third identical batch");
        assert_eq!(d.count, 3);

        let reversed = guard.record_turn("", &[batch()[1].clone(), batch()[0].clone()]);
        assert_eq!(
            reversed.expect("reordered batch is the same batch").count,
            4
        );
    }

    #[test]
    fn detects_unresolved_tool_call_streak_and_reports_non_exempt_call() {
        let mut guard = ToolCallLoopGuard::new(3, Vec::<String>::new());
        for i in 0..2 {
            let miss = LoopGuardCall::new(
                format!("missing_{i}"),
                r#"{"arg":1}"#,
                format!("Tool missing_{i} not found"),
            )
            .unresolved();
            assert!(guard.record_turn("", &[miss]).is_none());
        }
        let miss = LoopGuardCall::new("missing_x", "{}", "Unknown tool missing_x").unresolved();
        let d = guard
            .record_turn("", &[miss])
            .expect("third unresolved turn");
        assert_eq!(d.kind, LoopDetectionKind::UnresolvedToolCall);
        assert_eq!(d.tool_name, "missing_x");
        assert_eq!(d.count, 3);

        let mut guard = ToolCallLoopGuard::new(2, ["read"]);
        let mixed = || {
            vec![
                LoopGuardCall::new("read", r#"{"path":"a.ts"}"#, "file contents"),
                bash("echo a", Some("command output")),
            ]
        };
        assert!(guard.record_turn("", &mixed()).is_none());
        let d = guard.record_turn("", &mixed()).expect("second mixed batch");
        assert_eq!(d.tool_name, "bash");
        assert_eq!(d.result_summary, "command output");
    }

    #[test]
    fn redirect_text_names_tool_count_and_forbids_repeat() {
        let detection = RepeatedToolCallDetection {
            kind: LoopDetectionKind::RepeatedToolCall,
            tool_name: "bash".to_string(),
            count: 5,
            arguments_summary: r#"{"command":"pytest"}"#.to_string(),
            result_summary: "failed".to_string(),
        };
        let text = render_tool_call_loop_redirect(&detection);
        assert!(text.contains("tool_call_loop_detected"));
        assert!(text.contains("bash"));
        assert!(text.contains("5 consecutive turns"));
        assert!(text.contains("NEVER repeat"));
    }
}
