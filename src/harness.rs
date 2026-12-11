//! SPAVN orchestration constants and the pure decision logic that drives the unbounded
//! turn loop in [`crate::turn`].
//!
//! The agent loop (`run_agent_turn`) is large because it interleaves streaming, tool
//! dispatch, compaction, recovery retries, and verification gates. To keep that loop
//! readable and testable, every tunable threshold lives here as a named constant and every
//! branching decision is extracted into a pure function with its own unit tests. This means
//! the loop body only *calls* decisions — it never scatters magic numbers.
//!
//! All values are defaults; they can be surfaced to user config later without touching the
//! loop, since callers reference these constants by name.

use crate::spavn_engine::AgentPhase;

/// Local-model context guard: max read-only file reads executed per agent turn. Beyond this
/// budget the turn stops dispatching reads and asks the model to analyze what it already
/// gathered, avoiding local KV-cache prefill stalls on huge parallel reads.
pub const LOCAL_READ_BUDGET: usize = 5;

/// Repeat tool-call signatures before the loop escalates the current step to the cloud model.
/// A single repeat is noise; two identical steps mean the local model is stuck in a loop.
pub const MAX_REPEATS_BEFORE_ESCALATE: usize = 2;

/// Per-tier streaming/compaction token caps, applied by endpoint cost tier and context window.
pub const FREE_TOKEN_CAP: usize = 64_000;
pub const HIGH_CONTEXT_TOKEN_CAP: usize = 240_000;
pub const STANDARD_TOKEN_CAP: usize = 120_000;

/// Context-window size (tokens) above which an endpoint is treated as "high context".
pub const HIGH_CONTEXT_THRESHOLD: usize = 500_000;

/// Percentage of the context window at which a hard compaction runs (`80%`).
pub const HARD_COMPACT_RATIO_PCT: usize = 80;

/// Token usage that triggers turn-start Context Shaking (spill to recoverable files).
pub const FIRST_TURN_SHAKE_TOKENS: usize = 24_000;
pub const LOCAL_SHAKE_MIN_TOKENS: usize = 12_000;
pub const LOCAL_SHAKE_MAX_TOKENS: usize = 48_000;
pub const FREE_TURN_SHAKE_TOKENS: usize = 32_000;
pub const STANDARD_CLOUD_TURN_SHAKE_TOKENS: usize = 48_000;
pub const HIGH_CONTEXT_TURN_SHAKE_TOKENS: usize = 96_000;

/// Token threshold at which turn-start Context Shaking runs.
/// - Local models scale with their actual context window (`55%`, clamped to `12k..48k`) so small
///   16k–32k models shake before hard compaction while 64k–128k M-series models retain working memory.
/// - Free-tier endpoints use `32k` to respect tight TPM/RPM limits.
/// - All paid cloud models (regardless of name: Flash, Pro, Neon, Claude, GLM) scale purely by
///   their actual `max_ctx_tokens`: `96k` for >=500k windows, `48k` otherwise.
pub fn turn_start_shake_threshold(is_local: bool, is_free: bool, max_ctx_tokens: usize) -> usize {
    if is_local {
        if max_ctx_tokens == 0 {
            FIRST_TURN_SHAKE_TOKENS
        } else {
            ((max_ctx_tokens * 55) / 100).clamp(LOCAL_SHAKE_MIN_TOKENS, LOCAL_SHAKE_MAX_TOKENS)
        }
    } else if is_free {
        FREE_TURN_SHAKE_TOKENS
    } else if max_ctx_tokens >= HIGH_CONTEXT_THRESHOLD {
        HIGH_CONTEXT_TURN_SHAKE_TOKENS
    } else {
        STANDARD_CLOUD_TURN_SHAKE_TOKENS
    }
}
/// Prune budget for the "compact old tool messages" gate inside `compact_messages_for_model`.
/// Fallback when context is unknown, otherwise ~25% of the context window clamped to a sane range.
pub const COMPACT_PRUNE_BUDGET_FALLBACK: usize = 16_000;
pub const COMPACT_PRUNE_BUDGET_MIN: usize = 4_000;
pub const COMPACT_PRUNE_BUDGET_MAX: usize = 64_000;

/// Compute that prune budget. Unknown context (0) falls back to a fixed small budget.
pub fn compact_prune_budget(max_ctx_tokens: usize) -> usize {
    if max_ctx_tokens == 0 {
        COMPACT_PRUNE_BUDGET_FALLBACK
    } else {
        (max_ctx_tokens / 4).clamp(COMPACT_PRUNE_BUDGET_MIN, COMPACT_PRUNE_BUDGET_MAX)
    }
}

/// Message-count limits feeding the full-compaction gate.
pub const MESSAGE_COUNT_SOFT_LIMIT: usize = 160;
pub const MESSAGE_COUNT_HARD_LIMIT: usize = 6;

/// Turn-recovery retry ceilings for each auto-continuation gate.
pub const MAX_LENGTH_STOP_RETRIES: usize = 3;
pub const MAX_EMPTY_STOP_RETRIES: usize = 2;
pub const MAX_PREMATURE_STOP_RETRIES: usize = 2;

/// Maximum autonomous Zero-Stop Verification-Gate auto-fix rounds after file edits. An identical
/// diagnostic means the previous round changed nothing relevant, so the gate stops nudging
/// instead of burning another API turn on the same output.
pub const MAX_VERIFY_ROUNDS: usize = 4;

/// Maximum claim-gate retry rounds allowed per turn before accepting with a visible warning footer.
pub const MAX_CLAIM_GATE_ROUNDS: usize = 2;

/// Repeat count thresholds for the tool-call Loop Guard state machine.
/// Count 3: Keep warning the model in the tool result.
pub const LOOP_GUARD_WARN_THRESHOLD: usize = 3;
/// Count 4: Hard block — do NOT execute the tool, return a BLOCKED tool result.
pub const LOOP_GUARD_BLOCK_THRESHOLD: usize = 4;
/// Count 6: Hard stop — abort the agent turn and show a bilingual loop stop message.
pub const LOOP_GUARD_STOP_THRESHOLD: usize = 6;

/// Whether the local loop should escalate this step to the cloud model.
pub fn should_escalate_to_cloud(is_local: bool, repeat_count: usize) -> bool {
    is_local && repeat_count >= MAX_REPEATS_BEFORE_ESCALATE
}

/// Extended escalation trigger: escalates local models either when stuck in a tool repeat loop
/// or when consecutive test/verification failures reach 2+ rounds.
pub fn should_escalate_for_stuck_or_failures(
    is_local: bool,
    repeat_count: usize,
    consecutive_test_failures: usize,
) -> bool {
    is_local && (repeat_count >= MAX_REPEATS_BEFORE_ESCALATE || consecutive_test_failures >= 2)
}

/// Selects an adaptive `reasoning_effort` tier (`"low"`, `"medium"`, `"high"`) for cloud
/// reasoning models based on live turn signals:
/// - Failures, open failing tests, or tool-repeat signals -> `"high"`
/// - Active mutation phase or deeper turns (`step >= 3`) -> `"medium"`
/// - Early read/search reconnaissance steps -> `"low"` (faster TTFT, fewer wasted thinking tokens)
pub fn select_adaptive_reasoning_effort(
    has_failed_tests: bool,
    tool_failure_streak: usize,
    repeat_count: usize,
    turn_had_mutations: bool,
    step: usize,
) -> &'static str {
    if has_failed_tests || tool_failure_streak >= 2 || repeat_count >= 2 {
        "high"
    } else if turn_had_mutations || step >= 3 {
        "medium"
    } else {
        "low"
    }
}

/// Per-tier token cap for streaming/compaction decisions.
/// Driven purely by `is_free` and actual `max_ctx_tokens` — no model-name (`flash`) discrimination.
pub fn tier_token_cap(is_free: bool, max_ctx_tokens: usize) -> usize {
    if is_free {
        FREE_TOKEN_CAP
    } else if max_ctx_tokens >= HIGH_CONTEXT_THRESHOLD {
        HIGH_CONTEXT_TOKEN_CAP
    } else {
        STANDARD_TOKEN_CAP
    }
}

/// Hard-compaction threshold in tokens for a given endpoint, capped by its tier token cap.
pub fn hard_compact_threshold(max_ctx_tokens: usize, token_cap: usize) -> usize {
    ((max_ctx_tokens * HARD_COMPACT_RATIO_PCT) / 100).min(token_cap)
}

/// Whether a full compaction should run at the current turn position. At turn start
/// (`total_turn_steps == 0`) either the token threshold or the soft message-count limit can
/// trigger it; mid-turn only the token threshold applies, so we never destroy context merely
/// because `messages.len()` grew during an active edit pass.
pub fn should_full_compact(
    total_turn_steps: usize,
    effective_tok: usize,
    message_count: usize,
    compact_threshold: usize,
) -> bool {
    if total_turn_steps == 0 {
        (effective_tok >= compact_threshold || message_count > MESSAGE_COUNT_SOFT_LIMIT)
            && message_count > MESSAGE_COUNT_HARD_LIMIT
    } else {
        // Mid-turn the message-count gate must not gate the token threshold: a single tool result
        // can blow the window while `messages.len()` is still small (an 18 MB remote `search`
        // pushed a 1M-token session to 4.5M with six messages in play).
        effective_tok >= compact_threshold
    }
}

/// Retry-limit checks for the turn-recovery gates. Each is a tiny predicate so the loop reads
/// as an intent list rather than a wall of `< N` comparisons.
pub fn length_stop_allowed(retries: usize) -> bool {
    retries < MAX_LENGTH_STOP_RETRIES
}
pub fn empty_stop_allowed(retries: usize) -> bool {
    retries < MAX_EMPTY_STOP_RETRIES
}
pub fn premature_stop_allowed(retries: usize) -> bool {
    retries < MAX_PREMATURE_STOP_RETRIES
}
pub fn verify_rounds_allowed(rounds: usize) -> bool {
    rounds < MAX_VERIFY_ROUNDS
}
pub fn claim_gate_rounds_allowed(rounds: usize) -> bool {
    rounds < MAX_CLAIM_GATE_ROUNDS
}

/// State machine actions for repetitive or looping tool calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopGuardDecision {
    /// Count < 3: normal tool execution.
    Allow,
    /// Count == 3: execute the tool, but append a prominent warning to the tool result.
    Warn,
    /// Count 4..=5: do NOT execute the tool; return a BLOCKED tool result explaining the block.
    Block,
    /// Count >= 6: do NOT execute the tool; abort the turn and notify the user.
    StopTurn,
}

/// Evaluates the loop guard state machine given the observed execution count.
pub fn evaluate_loop_guard(count: usize) -> LoopGuardDecision {
    if count >= LOOP_GUARD_STOP_THRESHOLD {
        LoopGuardDecision::StopTurn
    } else if count >= LOOP_GUARD_BLOCK_THRESHOLD {
        LoopGuardDecision::Block
    } else if count >= LOOP_GUARD_WARN_THRESHOLD {
        LoopGuardDecision::Warn
    } else {
        LoopGuardDecision::Allow
    }
}

/// Hierarchy of verification evidence observed during an agent turn.
/// Stronger levels strictly outrank weaker levels:
/// `None < Compile < Test < Runtime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VerificationLevel {
    /// No verification command or file check was executed after the last edit.
    None = 0,
    /// Compiler / syntax checks (`cargo check`, `tsc`, `go vet`, `py_compile`, `node --check`).
    /// Proves type and syntax correctness only; never counts as behavioral proof.
    Compile = 1,
    /// Automated test suites (`cargo test`, `pytest`, `go test`, `npm test`, `jest`, `vitest`).
    Test = 2,
    /// Explicit runtime execution of program, script, curl, or smoke checks.
    Runtime = 3,
}

impl VerificationLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            VerificationLevel::None => "None",
            VerificationLevel::Compile => "Compile",
            VerificationLevel::Test => "Test",
            VerificationLevel::Runtime => "Runtime",
        }
    }

    /// Turkish and English badge text for user-visible footers.
    pub fn display_badge_tr_en(&self) -> (&'static str, &'static str) {
        match self {
            VerificationLevel::None => (
                "yapılmadı (davranış test edilmedi)",
                "none (behavior not tested)",
            ),
            VerificationLevel::Compile => (
                "yalnızca derleme (davranış test edilmedi)",
                "compile only (behavior not tested)",
            ),
            VerificationLevel::Test => ("testler çalıştırıldı", "tests executed"),
            VerificationLevel::Runtime => (
                "çalışma zamanı / smoke kontrolü yapıldı",
                "runtime / smoke check executed",
            ),
        }
    }
}

/// Splits a shell command line on top-level compound operators (`&&`, `||`, `;`, `|`),
/// respecting single/double quotes and stopping before any heredoc body (`<<EOF`).
fn split_compound_command(cmd: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let bytes = cmd.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < len {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = true;
            i += 1;
            continue;
        }
        // Heredoc (`<<EOF`, `<<'EOF'`, `<<-EOF`, excluding `<<<` here-string):
        // Everything after the current line's newline is heredoc payload, not shell subcommands.
        if b == b'<'
            && i + 1 < len
            && bytes[i + 1] == b'<'
            && (i + 2 >= len || bytes[i + 2] != b'<')
        {
            let line_end = cmd[i..].find('\n').map(|off| i + off).unwrap_or(len);
            parts.push(&cmd[start..line_end]);
            return parts;
        }
        if b == b';' || b == b'\n' {
            parts.push(&cmd[start..i]);
            start = i + 1;
            i += 1;
        } else if matches!(b, b'&' | b'|') && i + 1 < len && bytes[i + 1] == b {
            parts.push(&cmd[start..i]);
            start = i + 2;
            i += 2;
        } else if b == b'|' {
            parts.push(&cmd[start..i]);
            start = i + 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    if start < len {
        parts.push(&cmd[start..]);
    }
    parts
}

/// Strips quoted string literals (`'...'` and `"..."`) so arguments like
/// `git commit -m "fix cargo test"` do not false-match runner keywords.
fn strip_quoted_literals(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < len {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
                out.push(' ');
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
                out.push(' ');
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = true;
            i += 1;
            continue;
        }
        out.push(b as char);
        i += 1;
    }
    out
}

fn has_word_token(haystack: &str, token: &str) -> bool {
    haystack.split_whitespace().any(|w| {
        w == token
            || w.strip_prefix("./").unwrap_or(w) == token
            || w.rsplit('/').next().unwrap_or(w) == token
    })
}

/// Strips leading environment variable assignments (`KEY=val`) and execution wrappers
/// (`sudo`, `env`, `nohup`, `time`, `nice`, `stdbuf`, `timeout <duration>`).
fn strip_env_vars_and_wrappers(mut s: &str) -> &str {
    loop {
        s = s.trim();
        // Drop shell line-continuation backslashes left behind after splitting `&& \` or `KEY=val \`
        if let Some(rest) = s.strip_prefix('\\') {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                s = rest.trim_start();
                continue;
            }
        }
        for prefix in ["sudo ", "env ", "nohup ", "time "] {
            if let Some(rest) = s.strip_prefix(prefix) {
                s = rest.trim_start();
                continue;
            }
        }
        if let Some(rest) = s.strip_prefix("nice ") {
            let mut r = rest.trim_start();
            if let Some(after_n) = r.strip_prefix("-n ") {
                if let Some((_, after_val)) = after_n.trim_start().split_once(char::is_whitespace) {
                    r = after_val;
                }
            } else if r.starts_with('-') {
                if let Some((_, after_flag)) = r.split_once(char::is_whitespace) {
                    r = after_flag;
                }
            }
            s = r;
            continue;
        }
        if let Some(rest) = s.strip_prefix("stdbuf ") {
            let mut r = rest.trim_start();
            while r.starts_with('-') {
                if let Some((_, after_flag)) = r.split_once(char::is_whitespace) {
                    r = after_flag.trim_start();
                } else {
                    break;
                }
            }
            s = r;
            continue;
        }
        if let Some(rest) = s.strip_prefix("timeout ") {
            let mut r = rest.trim_start();
            while r.starts_with('-') {
                if let Some((flag, after_flag)) = r.split_once(char::is_whitespace) {
                    r = after_flag.trim_start();
                    if matches!(flag, "-k" | "-s" | "--kill-after" | "--signal") {
                        if let Some((_, after_val)) = r.split_once(char::is_whitespace) {
                            r = after_val.trim_start();
                        }
                    }
                } else {
                    break;
                }
            }
            // Strip the duration token (e.g., `240`, `240s`, `5m`)
            if let Some((dur, after_dur)) = r.split_once(char::is_whitespace) {
                if dur.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    s = after_dur.trim_start();
                    continue;
                }
            }
        }
        if let Some((first_word, rest)) = s.split_once(char::is_whitespace) {
            if matches!(first_word, "sudo" | "env" | "nohup" | "time") {
                s = rest;
                continue;
            }
            if first_word.contains('=')
                && !first_word.starts_with("./")
                && !first_word.starts_with('/')
                && !first_word.starts_with('-')
            {
                s = rest;
                continue;
            }
        }
        break;
    }
    s.trim()
}

/// Classifies a single shell command without compound operators.
fn classify_single_subcommand(subcmd: &str, modified_files: &[String]) -> VerificationLevel {
    let raw_clean = strip_env_vars_and_wrappers(subcmd);
    if raw_clean.is_empty() {
        return VerificationLevel::None;
    }
    let unquoted = strip_quoted_literals(raw_clean);
    let lower = unquoted.to_ascii_lowercase();
    let first_word = lower
        .split_whitespace()
        .next()
        .map(|w| w.rsplit('/').next().unwrap_or(w))
        .unwrap_or("");

    // Non-verification shell/VCS/file utilities never count as Test or Compile even if their
    // arguments mention test runner names (e.g. `git commit -m "fix cargo test"`).
    if matches!(
        first_word,
        "git"
            | "echo"
            | "printf"
            | "grep"
            | "rg"
            | "sed"
            | "awk"
            | "cat"
            | "head"
            | "tail"
            | "ls"
            | "cp"
            | "mv"
            | "rm"
            | "mkdir"
            | "touch"
            | "chmod"
            | "chown"
            | "install"
            | "gh"
            | "brew"
            | "tar"
            | "find"
            | "cd"
            | "pwd"
            | "export"
            | "alias"
            | "true"
            | "false"
    ) {
        return VerificationLevel::None;
    }

    // 1. Automated test suites (VerificationLevel::Test)
    // Rust test
    let is_rust_test = lower.contains("cargo test")
        || lower.contains("cargo nextest")
        || (first_word == "cargo" && has_word_token(&lower, "test"));
    // Python test
    let is_py_test = has_word_token(&lower, "pytest")
        || has_word_token(&lower, "py.test")
        || lower.contains("python -m unittest")
        || lower.contains("python3 -m unittest")
        || lower.contains("python -m pytest")
        || lower.contains("python3 -m pytest");
    // Go test
    let is_go_test = lower.contains("go test");
    // JS/TS test
    let is_js_test = lower.contains("npm test")
        || lower.contains("npm run test")
        || lower.contains("npm t ")
        || lower.ends_with("npm t")
        || lower.contains("pnpm test")
        || lower.contains("pnpm run test")
        || lower.contains("pnpm t ")
        || lower.ends_with("pnpm t")
        || lower.contains("yarn test")
        || lower.contains("yarn run test")
        || lower.contains("bun test")
        || has_word_token(&lower, "vitest")
        || has_word_token(&lower, "jest")
        || lower.contains("node --test")
        || lower.contains("tsx --test")
        || lower.contains("deno test");
    // Swift / JVM / Ruby / Elixir / CTest / .NET tests
    let is_other_test = lower.contains("swift test")
        || has_word_token(&lower, "ctest")
        || lower.contains("mix test")
        || lower.contains("mvn test")
        || lower.contains("gradle test")
        || lower.contains("gradlew test")
        || lower.contains("dotnet test")
        || has_word_token(&lower, "rspec")
        || lower.contains("flutter test")
        || lower.contains("dart test")
        || lower.contains("composer test")
        || has_word_token(&lower, "phpunit")
        || lower.contains("rake test")
        || lower.contains("make test")
        || lower.contains("just test")
        || lower.contains("bazel test")
        || lower.contains("sbt test")
        || lower.contains("cabal test")
        || lower.contains("stack test");

    if is_rust_test || is_py_test || is_go_test || is_js_test || is_other_test {
        return VerificationLevel::Test;
    }

    // 2. Compilation / syntax / static analysis checks (VerificationLevel::Compile)
    // Rust compile/lint
    let is_rust_compile = lower.contains("cargo check")
        || lower.contains("cargo clippy")
        || lower.contains("cargo build");
    // TypeScript compile
    let is_ts_compile = lower == "tsc"
        || lower.starts_with("tsc ")
        || lower.ends_with(" tsc")
        || lower.contains(" tsc ")
        || lower.contains("npx tsc")
        || lower.contains("pnpm tsc")
        || lower.contains("yarn tsc")
        || lower.contains("bun x tsc");
    // Go compile/vet
    let is_go_compile = lower.contains("go vet") || lower.contains("go build");
    // Python syntax check
    let is_py_compile = lower.contains("py_compile")
        || lower.contains("mypy")
        || lower.contains("flake8")
        || lower.contains("ruff check");
    // Node syntax check
    let is_node_compile = lower.contains("node --check") || lower.contains("node -c ");
    // Generic builds
    let is_generic_build = lower.contains("npm run build")
        || lower.contains("pnpm build")
        || lower.contains("pnpm run build")
        || lower.contains("yarn build")
        || lower.contains("bun run build")
        || lower.contains("swift build")
        || lower.contains("javac ")
        || lower.contains("mvn compile")
        || lower.contains("gradle compile")
        || lower.contains("cmake --build")
        || lower.contains("ninja");

    if is_rust_compile
        || is_ts_compile
        || is_go_compile
        || is_py_compile
        || is_node_compile
        || is_generic_build
    {
        return VerificationLevel::Compile;
    }

    // 3. Runtime / smoke execution (VerificationLevel::Runtime)
    // HTTP endpoints check
    let is_curl = lower.starts_with("curl ") || lower.contains(" curl ");
    // Running built binary directly
    let is_binary_run = lower.contains("cargo run")
        || lower.starts_with("./target/debug/")
        || lower.starts_with("./target/release/")
        || lower.starts_with("./bin/")
        || lower.contains("/target/debug/")
        || lower.contains("/target/release/");
    // Direct script interpreter execution (excluding the syntax/test checks handled above)
    let is_script_run = (lower.starts_with("python ") || lower.starts_with("python3 "))
        || (lower.starts_with("node ") && !lower.contains("--check") && !lower.contains("--test"))
        || (lower.starts_with("tsx ") && !lower.contains("--test"))
        || lower.starts_with("ts-node ")
        || (lower.starts_with("bun run ") && !lower.contains("build") && !lower.contains("test"))
        || lower.starts_with("bash ")
        || lower.starts_with("sh ");
    // Explicit smoke test commands
    let is_smoke_label =
        lower.contains("smoke") || lower.contains("# smoke") || lower.contains("--smoke");
    // Check if the command explicitly runs any file mutated in this turn
    let runs_modified_file = modified_files.iter().any(|f| {
        let f_lower = f.to_ascii_lowercase();
        let f_name = std::path::Path::new(&f_lower)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        (!f_name.is_empty() && lower.contains(f_name)) || lower.contains(&f_lower)
    });

    if is_curl || is_binary_run || is_script_run || is_smoke_label || runs_modified_file {
        return VerificationLevel::Runtime;
    }

    VerificationLevel::None
}

/// Classifies a shell command into the strongest [`VerificationLevel`] it exercises.
///
/// Compound commands chained with `&&`, `||`, `;`, or `|` are decomposed into individual
/// subcommands, and the strongest level observed is returned.
pub fn classify_verification_command(
    cmd_text: &str,
    modified_files: &[String],
) -> VerificationLevel {
    let mut strongest = VerificationLevel::None;
    for part in split_compound_command(cmd_text) {
        let level = classify_single_subcommand(part, modified_files);
        if level > strongest {
            strongest = level;
            if strongest == VerificationLevel::Runtime {
                break;
            }
        }
    }
    strongest
}

/// Pulls the command string out of raw shell tool arguments (JSON or a bare string).
fn shell_command_text(raw_args: &str) -> (String, Option<serde_json::Value>) {
    let trimmed = raw_args.trim();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return (trimmed.to_string(), None);
    };
    let cmd = ["command", "cmd", "script", "shell"]
        .iter()
        .find_map(|k| v.get(*k).and_then(|x| x.as_str()).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string();
    (cmd, Some(v))
}

/// Extracts the command from raw tool arguments (JSON or raw string) and classifies it.
/// If the model explicitly labeled the call as a smoke test via JSON argument fields,
/// elevates the verification level to [`VerificationLevel::Runtime`].
pub fn classify_shell_tool_call(raw_args: &str, modified_files: &[String]) -> VerificationLevel {
    let (cmd, parsed) = shell_command_text(raw_args);
    if let Some(ref v) = parsed {
        if let Some(lang) = v.get("lang").and_then(|x| x.as_str()) {
            if matches!(
                lang.trim().to_ascii_lowercase().as_str(),
                "py" | "python" | "js" | "node" | "ts"
            ) && !cmd.trim().is_empty()
            {
                return VerificationLevel::Runtime;
            }
        }
    }
    let mut level = classify_verification_command(&cmd, modified_files);
    if let Some(v) = parsed {
        let is_smoke_flag = v.get("smoke").and_then(|x| x.as_bool()).unwrap_or(false)
            || v.get("label")
                .and_then(|x| x.as_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("smoke"))
            || v.get("type")
                .and_then(|x| x.as_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("smoke"));
        if is_smoke_flag && !cmd.trim().is_empty() && level < VerificationLevel::Runtime {
            level = VerificationLevel::Runtime;
        }
    }
    level
}

fn normalize_test_tokens(cleaned: &str) -> Vec<String> {
    let raw: Vec<&str> = cleaned.split_whitespace().collect();
    let Some(ecosystem) = TestEcosystem::from_tokens(&raw) else {
        return raw
            .into_iter()
            .filter(|t| !t.contains('>') && !t.contains('<') && *t != "\\" && *t != "--")
            .map(str::to_string)
            .collect();
    };

    let prefix_len = ecosystem.runner_prefix_len(&raw);
    let mut out = Vec::with_capacity(raw.len());
    for tok in &raw[..prefix_len] {
        out.push((*tok).to_string());
    }

    // Denylist normalization: keep ONLY narrowing flags (and their values) plus positional
    // targets/filters. Every other `-...` / `--...` flag (including future/unknown ones like
    // `-trimpath`, `--timings`, `--strict-markers`) is automatically treated as non-narrowing.
    let mut i = prefix_len;
    while i < raw.len() {
        let tok = raw[i];
        if tok.contains('>') || tok.contains('<') || tok == "\\" || tok == "--" {
            i += 1;
            continue;
        }
        // Normalize Rust `--package=foo` / `--package foo` -> `-p foo`.
        if ecosystem == TestEcosystem::Rust {
            if let Some(pkg) = tok.strip_prefix("--package=") {
                out.push("-p".to_string());
                out.push(pkg.to_string());
                i += 1;
                continue;
            }
            if tok == "--package" {
                out.push("-p".to_string());
                i += 1;
                if i < raw.len() {
                    out.push(raw[i].to_string());
                    i += 1;
                }
                continue;
            }
        }
        if tok.starts_with('-') {
            if ecosystem.is_narrowing_value_flag(tok) {
                out.push(tok.to_string());
                i += 1;
                if i < raw.len() {
                    out.push(raw[i].to_string());
                    i += 1;
                }
                continue;
            }
            if ecosystem.is_narrowing_standalone_flag(tok) {
                out.push(tok.to_string());
                i += 1;
                continue;
            }
            // Non-narrowing flag: drop it (and its separate value argument if it takes one).
            i += 1;
            if ecosystem.takes_separate_non_narrowing_value(tok)
                && i < raw.len()
                && !raw[i].starts_with('-')
                && raw[i] != "."
                && raw[i] != "./..."
                && !looks_like_test_file_arg(raw[i])
            {
                i += 1;
            }
            continue;
        }
        // Positional argument (test filter, package path, or test file) -> preserve.
        out.push(tok.to_string());
        i += 1;
    }
    out
}

/// Test commands inside one shell call, as whitespace tokens with wrappers, redirections,
/// and per-ecosystem non-narrowing display/profile flags dropped
/// (`nohup timeout 240 cargo test --release 2>&1` → `["cargo", "test"]`,
/// `go test -race -count=1 -v ./...` → `["go", "test", "./..."]`).
fn test_invocations(cmd: &str, modified_files: &[String]) -> Vec<Vec<String>> {
    split_compound_command(cmd)
        .into_iter()
        .filter(|part| classify_single_subcommand(part, modified_files) == VerificationLevel::Test)
        .map(|part| {
            let cleaned = strip_env_vars_and_wrappers(part);
            normalize_test_tokens(cleaned)
        })
        .filter(|tokens| !tokens.is_empty())
        .collect()
}

/// Detects whether a compound command (`cargo test && git push ...`) that exited non-zero
/// actually passed its test subcommand(s) and only failed in a subsequent non-test subcommand.
fn compound_test_subcommand_passed(
    cmd: &str,
    tool_output: &str,
    modified_files: &[String],
) -> bool {
    if tool_output.is_empty()
        || tool_output.contains("[SPAVN Timeout:")
        || crate::tools::has_compiler_or_test_error_signature(tool_output)
    {
        return false;
    }
    let parts = split_compound_command(cmd);
    if parts.len() < 2 {
        return false;
    }
    // Check that there is at least one non-test subcommand after a test subcommand
    let mut saw_test = false;
    let mut saw_non_test_after_test = false;
    for part in parts {
        let lvl = classify_single_subcommand(part, modified_files);
        if lvl == VerificationLevel::Test {
            saw_test = true;
        } else if saw_test && !part.trim().is_empty() {
            saw_non_test_after_test = true;
        }
    }
    if !saw_non_test_after_test {
        return false;
    }
    // Verify the output contains an explicit test suite pass marker and zero failures
    let has_rust_pass = tool_output.contains("test result: ok.") && !tool_output.contains("FAILED");
    let has_pytest_or_jest_pass = (tool_output.contains(" passed")
        || tool_output.contains("PASS "))
        && !tool_output.contains(" failed")
        && !tool_output.contains("FAIL ");
    let has_go_pass = tool_output.contains("\nok  \t") && !tool_output.contains("--- FAIL:");
    let has_node_tap_pass = tool_output.contains("# pass ")
        && tool_output.contains("# fail 0")
        && !tool_output.contains("\nnot ok ");
    has_rust_pass || has_pytest_or_jest_pass || has_go_pass || has_node_tap_pass
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestEcosystem {
    Rust,
    Go,
    Python,
    JsTs,
    Swift,
    Ctest,
    Elixir,
    Jvm,
    Ruby,
    Dotnet,
}

impl TestEcosystem {
    fn from_tokens<S: AsRef<str>>(tokens: &[S]) -> Option<Self> {
        let first = tokens.first().map(|s| {
            let raw = s.as_ref();
            raw.rsplit('/').next().unwrap_or(raw)
        })?;
        match first {
            "cargo" => Some(Self::Rust),
            "go" => Some(Self::Go),
            "pytest" | "py.test" => Some(Self::Python),
            "python" | "python3" => {
                if tokens
                    .iter()
                    .any(|t| matches!(t.as_ref(), "pytest" | "unittest"))
                {
                    Some(Self::Python)
                } else {
                    None
                }
            }
            "npm" | "pnpm" | "yarn" | "bun" | "node" | "tsx" | "vitest" | "jest" | "deno" => {
                Some(Self::JsTs)
            }
            "npx" => {
                if tokens
                    .iter()
                    .any(|t| matches!(t.as_ref(), "vitest" | "jest" | "tsx" | "mocha"))
                {
                    Some(Self::JsTs)
                } else {
                    None
                }
            }
            "swift" => Some(Self::Swift),
            "ctest" => Some(Self::Ctest),
            "mix" => Some(Self::Elixir),
            "mvn" | "mvnw" | "gradle" | "gradlew" => Some(Self::Jvm),
            "rspec" => Some(Self::Ruby),
            "bundle" => {
                if tokens.iter().any(|t| t.as_ref() == "rspec") {
                    Some(Self::Ruby)
                } else {
                    None
                }
            }
            "dotnet" => Some(Self::Dotnet),
            _ => None,
        }
    }

    /// Length of the runner invocation prefix to preserve verbatim before flag normalization
    /// (e.g. `node --import tsx --test` -> 4, `python3 -m pytest` -> 3, `cargo test` -> 2).
    fn runner_prefix_len(self, raw: &[&str]) -> usize {
        let s = |i: usize| raw.get(i).copied().unwrap_or("");
        let first_base = s(0).rsplit('/').next().unwrap_or(s(0));
        match self {
            Self::Rust => {
                if raw.len() >= 3 && s(1) == "nextest" && s(2) == "run" {
                    3
                } else if raw.len() >= 2 && s(1) == "test" {
                    2
                } else {
                    1
                }
            }
            Self::Go => {
                if raw.len() >= 2 && s(1) == "test" {
                    2
                } else {
                    1
                }
            }
            Self::Python => {
                if matches!(first_base, "python" | "python3") && s(1) == "-m" {
                    if s(2) == "unittest" && s(3) == "discover" {
                        4
                    } else if raw.len() >= 3 {
                        3
                    } else {
                        1
                    }
                } else {
                    1
                }
            }
            Self::JsTs => match (first_base, s(1), s(2), s(3)) {
                ("node", "--import", "tsx", "--test") => 4,
                ("npx", "tsx", "--test", _)
                | ("npx", "vitest", "run", _)
                | ("npm" | "pnpm" | "yarn", "run", "test", _) => 3,
                ("node" | "tsx", "--test", _, _)
                | ("npx", "vitest" | "jest" | "mocha", _, _)
                | ("vitest", "run", _, _)
                | ("npm" | "pnpm" | "yarn" | "bun" | "deno", "test" | "t", _, _) => 2,
                _ => 1,
            },
            Self::Swift | Self::Elixir | Self::Jvm | Self::Dotnet => {
                if raw.len() >= 2 && s(1) == "test" {
                    2
                } else {
                    1
                }
            }
            Self::Ctest => 1,
            Self::Ruby => {
                if first_base == "bundle" && s(1) == "exec" && s(2) == "rspec" {
                    3
                } else {
                    1
                }
            }
        }
    }

    /// Denylist: standalone flags (including `flag=value` forms) that NARROW which tests run.
    /// Any other flag not matched here (or in `is_narrowing_value_flag`) is automatically
    /// dropped as non-narrowing — including unknown or future runner flags.
    fn is_narrowing_standalone_flag(self, tok: &str) -> bool {
        match self {
            Self::Rust => {
                matches!(tok, "--doc" | "--ignored" | "--include-ignored" | "--exact")
                    || [
                        "-p=",
                        "--test=",
                        "--bin=",
                        "--example=",
                        "--skip=",
                        "-E=",
                        "--filter-expr=",
                    ]
                    .iter()
                    .any(|p| tok.starts_with(p))
            }
            Self::Go => {
                tok == "-short"
                    || ["-run=", "-skip=", "-bench=", "-fuzz=", "-tags="]
                        .iter()
                        .any(|p| tok.starts_with(p))
            }
            Self::Python => ["-k=", "-m=", "--ignore=", "--ignore-glob=", "--deselect="]
                .iter()
                .any(|p| tok.starts_with(p)),
            Self::JsTs => [
                "-t=",
                "--testNamePattern=",
                "--test-name-pattern=",
                "--grep=",
                "-g=",
                "--filter=",
                "--testPathPattern=",
            ]
            .iter()
            .any(|p| tok.starts_with(p)),
            Self::Swift => ["--filter=", "--skip="].iter().any(|p| tok.starts_with(p)),
            Self::Ctest => [
                "-R=",
                "--tests-regex=",
                "-E=",
                "--exclude-regex=",
                "-L=",
                "--label-regex=",
            ]
            .iter()
            .any(|p| tok.starts_with(p)),
            Self::Elixir => {
                tok == "--stale" || ["--only=", "--exclude="].iter().any(|p| tok.starts_with(p))
            }
            Self::Jvm => ["-Dtest=", "--tests="].iter().any(|p| tok.starts_with(p)),
            Self::Ruby => ["--example=", "-e=", "--tag=", "-t="]
                .iter()
                .any(|p| tok.starts_with(p)),
            Self::Dotnet => tok.starts_with("--filter="),
        }
    }

    /// Denylist: flags that consume a separate following value token and NARROW test scope.
    /// Both the flag and its value are preserved so narrower runs never clear broader failures.
    fn is_narrowing_value_flag(self, tok: &str) -> bool {
        match self {
            Self::Rust => matches!(
                tok,
                "-p" | "--test" | "--bin" | "--example" | "--skip" | "-E" | "--filter-expr"
            ),
            Self::Go => matches!(tok, "-run" | "-skip" | "-bench" | "-fuzz" | "-tags"),
            Self::Python => matches!(
                tok,
                "-k" | "-m" | "--ignore" | "--ignore-glob" | "--deselect"
            ),
            Self::JsTs => matches!(
                tok,
                "-t" | "--testNamePattern"
                    | "--test-name-pattern"
                    | "--grep"
                    | "-g"
                    | "--filter"
                    | "--testPathPattern"
            ),
            Self::Swift => matches!(tok, "--filter" | "--skip"),
            Self::Ctest => matches!(
                tok,
                "-R" | "--tests-regex" | "-E" | "--exclude-regex" | "-L" | "--label-regex" | "-I"
            ),
            Self::Elixir => matches!(tok, "--only" | "--exclude"),
            Self::Jvm => matches!(tok, "--tests"),
            Self::Ruby => matches!(tok, "-e" | "--example" | "-t" | "--tag"),
            Self::Dotnet => matches!(tok, "--filter"),
        }
    }

    /// Space-separated value flags that do NOT narrow scope, so their following value token
    /// is also discarded (and not mistaken for a positional test filter).
    /// (`flag=value` forms are single tokens and already dropped automatically.)
    fn takes_separate_non_narrowing_value(self, tok: &str) -> bool {
        match self {
            Self::Rust => matches!(
                tok,
                "--manifest-path"
                    | "--color"
                    | "--test-threads"
                    | "--format"
                    | "--jobs"
                    | "-j"
                    | "--message-format"
                    | "--profile"
                    | "--target-dir"
                    | "--retries"
                    | "--status-level"
                    | "--success-output"
                    | "--failure-output"
            ),
            Self::Go => matches!(
                tok,
                "-count"
                    | "-timeout"
                    | "-p"
                    | "-parallel"
                    | "-cpu"
                    | "-covermode"
                    | "-coverprofile"
                    | "-coverpkg"
                    | "-vet"
                    | "-shuffle"
                    | "-outputdir"
                    | "-memprofile"
                    | "-cpuprofile"
            ),
            Self::Python => matches!(
                tok,
                "--tb"
                    | "--maxfail"
                    | "--durations"
                    | "--cov-report"
                    | "--color"
                    | "--capture"
                    | "--junitxml"
                    | "-n"
            ),
            Self::JsTs => matches!(
                tok,
                "--reporter"
                    | "--reporters"
                    | "--test-reporter"
                    | "--maxWorkers"
                    | "--pool"
                    | "--timeout"
                    | "--concurrency"
            ),
            Self::Swift => matches!(
                tok,
                "--configuration" | "-c" | "--num-workers" | "--xunit-output" | "--sanitize"
            ),
            Self::Ctest => matches!(
                tok,
                "-j" | "--parallel"
                    | "--timeout"
                    | "--repeat"
                    | "--test-dir"
                    | "-C"
                    | "--build-config"
            ),
            Self::Elixir => matches!(
                tok,
                "--max-failures" | "--seed" | "--timeout" | "--formatter"
            ),
            Self::Jvm => matches!(tok, "--console" | "-T" | "--threads"),
            Self::Ruby => matches!(tok, "--format" | "-f" | "--order" | "--seed"),
            Self::Dotnet => matches!(
                tok,
                "-v" | "--verbosity"
                    | "-c"
                    | "--configuration"
                    | "--logger"
                    | "--results-directory"
                    | "-r"
            ),
        }
    }

    /// Returns true if `tokens` (already normalized) is an unfiltered full-suite run for `self`.
    fn is_unfiltered_full_suite(self, tokens: &[String]) -> bool {
        let s: Vec<&str> = tokens.iter().map(String::as_str).collect();
        let is_glob_all = |arg: &str| arg.contains('*');
        match self {
            Self::Rust => matches!(
                s.as_slice(),
                ["cargo", "test"] | ["cargo", "nextest", "run"]
            ),
            Self::Go => matches!(s.as_slice(), ["go", "test"] | ["go", "test", "./..."]),
            Self::Python => matches!(
                s.as_slice(),
                ["pytest"]
                    | ["py.test"]
                    | ["python", "-m", "pytest"]
                    | ["python3", "-m", "pytest"]
                    | ["python", "-m", "unittest"]
                    | ["python3", "-m", "unittest"]
                    | ["python", "-m", "unittest", "discover"]
                    | ["python3", "-m", "unittest", "discover"]
            ),
            Self::JsTs => match s.as_slice() {
                ["npm", "test"]
                | ["npm", "run", "test"]
                | ["npm", "t"]
                | ["pnpm", "test"]
                | ["pnpm", "run", "test"]
                | ["pnpm", "t"]
                | ["yarn", "test"]
                | ["yarn", "run", "test"]
                | ["bun", "test"]
                | ["deno", "test"]
                | ["vitest"]
                | ["vitest", "run"]
                | ["npx", "vitest"]
                | ["npx", "vitest", "run"]
                | ["jest"]
                | ["npx", "jest"]
                | ["node", "--test"]
                | ["tsx", "--test"]
                | ["npx", "tsx", "--test"]
                | ["node", "--import", "tsx", "--test"] => true,
                ["node", "--test", pat]
                | ["tsx", "--test", pat]
                | ["npx", "tsx", "--test", pat]
                | ["node", "--import", "tsx", "--test", pat]
                    if is_glob_all(pat) =>
                {
                    true
                }
                _ => false,
            },
            Self::Swift => matches!(s.as_slice(), ["swift", "test"]),
            Self::Ctest => matches!(s.as_slice(), ["ctest"]),
            Self::Elixir => matches!(s.as_slice(), ["mix", "test"]),
            Self::Jvm => matches!(
                s.as_slice(),
                ["mvn", "test"]
                    | ["./mvnw", "test"]
                    | ["mvnw", "test"]
                    | ["gradle", "test"]
                    | ["./gradlew", "test"]
                    | ["gradlew", "test"]
            ),
            Self::Ruby => matches!(s.as_slice(), ["rspec"] | ["bundle", "exec", "rspec"]),
            Self::Dotnet => matches!(s.as_slice(), ["dotnet", "test"]),
        }
    }

    /// Ecosystem-specific package/file-scope subsumption rules (narrower than full-suite).
    fn narrow_scope_clears(self, run: &[String], failed: &[String]) -> bool {
        match self {
            Self::Go => {
                // Unfiltered Go package run (`go test .` or `go test ./pkg/foo`) clears a
                // `-run`/`-skip` filtered failure targeting the same package (or implicit `.`).
                if run.len() == 3
                    && run[0] == "go"
                    && run[1] == "test"
                    && !run[2].starts_with('-')
                    && failed.len() >= 3
                    && failed[0] == "go"
                    && failed[1] == "test"
                {
                    let pkg = run[2].as_str();
                    return failed.last().map(String::as_str) == Some(pkg)
                        || (pkg == "."
                            && failed[2..]
                                .iter()
                                .all(|t| t.starts_with('-') || !looks_like_test_file_arg(t)));
                }
                false
            }
            Self::Python => {
                // `pytest tests/test_a.py` clears `pytest tests/test_a.py::test_foo`
                // and `pytest tests/` clears `pytest tests/test_a.py`.
                if let (Some(run_target), Some(failed_target)) = (run.last(), failed.last()) {
                    let run_prefix = &run[..run.len() - 1];
                    if !run_prefix.is_empty()
                        && failed.starts_with(run_prefix)
                        && !run_target.starts_with('-')
                    {
                        if let Some(rest) = failed_target.strip_prefix(run_target.as_str()) {
                            if rest.starts_with("::")
                                || (run_target.ends_with('/') && !rest.is_empty())
                            {
                                return true;
                            }
                        }
                    }
                }
                false
            }
            Self::Ruby | Self::Elixir => {
                // `rspec spec/a_spec.rb` clears `rspec spec/a_spec.rb:42`
                // `mix test test/a_test.exs` clears `mix test test/a_test.exs:42`
                if let (Some(run_target), Some(failed_target)) = (run.last(), failed.last()) {
                    let run_prefix = &run[..run.len() - 1];
                    if !run_prefix.is_empty()
                        && failed.starts_with(run_prefix)
                        && !run_target.starts_with('-')
                    {
                        if let Some(rest) = failed_target.strip_prefix(run_target.as_str()) {
                            if rest.starts_with(':') {
                                return true;
                            }
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }
}

fn classify_test_ecosystem(tokens: &[String]) -> Option<TestEcosystem> {
    TestEcosystem::from_tokens(tokens)
}

/// Returns true if `tokens` represents an unfiltered full-suite test invocation for its ecosystem
/// (e.g., `npm test`, `node --import tsx --test src/**/*.test.ts`, `cargo test`, `pytest`, `go test ./...`).
fn is_unfiltered_full_suite_run(tokens: &[String]) -> bool {
    classify_test_ecosystem(tokens).is_some_and(|eco| eco.is_unfiltered_full_suite(tokens))
}

fn looks_like_test_file_arg(token: &str) -> bool {
    !token.starts_with('-')
        && (token.contains('/')
            || token.ends_with(".ts")
            || token.ends_with(".tsx")
            || token.ends_with(".js")
            || token.ends_with(".jsx")
            || token.ends_with(".mjs")
            || token.ends_with(".cjs")
            || token.ends_with(".py")
            || token.ends_with(".rs")
            || token.ends_with(".go")
            || token.ends_with(".rb")
            || token.ends_with(".exs")
            || token.ends_with(".swift")
            || token.ends_with(".cs"))
}

/// Determines whether a passing test invocation `run` covers and clears a previously failed
/// invocation `failed`.
fn test_run_clears_failed(run: &[String], failed: &[String]) -> bool {
    if run == failed {
        return true;
    }
    if failed.starts_with(run) {
        if is_unfiltered_full_suite_run(run) {
            return true;
        }
        // If `run` already specifies file target(s), only clear `failed` if the trailing tokens
        // in `failed` are narrowing flags (e.g. `-k slow`), NOT additional test files omitted by `run`.
        let extra = &failed[run.len()..];
        if !extra.iter().any(|tok| looks_like_test_file_arg(tok)) {
            return true;
        }
    }
    // Wildcard/glob suffix on the same runner prefix (e.g. `node --import tsx --test src/**/*.test.ts`
    // clears `node --import tsx --test src/emaTts.test.ts src/managerClosing.test.ts`).
    if let Some((last, prefix)) = run.split_last() {
        if !prefix.is_empty() && last.contains('*') && failed.starts_with(prefix) {
            let glob_dir_prefix = last.split('*').next().unwrap_or("");
            let remaining = &failed[prefix.len()..];
            if !remaining.is_empty() && remaining.iter().all(|arg| arg.starts_with(glob_dir_prefix))
            {
                return true;
            }
        }
    }
    if let (Some(run_eco), Some(failed_eco)) = (
        classify_test_ecosystem(run),
        classify_test_ecosystem(failed),
    ) {
        if run_eco == failed_eco {
            if run_eco.is_unfiltered_full_suite(run) {
                return true;
            }
            if run_eco.narrow_scope_clears(run, failed) {
                return true;
            }
        }
    }
    false
}

/// Test runs that failed during a turn and have not been re-run green since.
///
/// A failing test is evidence the change is broken. A later green run only clears it when it
/// covers at least as much: the same command or a broader one, i.e. one whose tokens are a
/// prefix of the failed command (`cargo test` clears a failed `cargo test parser`, while
/// `cargo test parser` does not clear a failed `cargo test`). While any failure stays open, no
/// shell call earns more than [`VerificationLevel::Compile`].
#[derive(Debug, Default)]
pub struct FailedTestRuns {
    open: Vec<Vec<String>>,
    /// A test command finished green after the most recent edit. Smoke/runtime checks never
    /// set this: they prove one path works, not that the rest of the suite still passes.
    green_since_edit: bool,
}

impl FailedTestRuns {
    /// Feeds one finished shell call and returns the verification level it earns.
    pub fn observe(
        &mut self,
        raw_args: &str,
        succeeded: bool,
        modified_files: &[String],
    ) -> VerificationLevel {
        self.observe_with_output(raw_args, succeeded, "", modified_files)
    }

    /// Feeds one finished shell call along with its captured output and returns the
    /// verification level it earns. Inspects `tool_output` so that compound commands like
    /// `cargo test && git push` where `cargo test` passed (`test result: ok.`) and `git push`
    /// failed do not falsely poison `FailedTestRuns`.
    pub fn observe_with_output(
        &mut self,
        raw_args: &str,
        succeeded: bool,
        tool_output: &str,
        modified_files: &[String],
    ) -> VerificationLevel {
        let (cmd, parsed) = shell_command_text(raw_args);
        if let Some(ref v) = parsed {
            if let Some(lang) = v.get("lang").and_then(|x| x.as_str()) {
                if matches!(
                    lang.trim().to_ascii_lowercase().as_str(),
                    "py" | "python" | "js" | "node" | "ts"
                ) {
                    if !succeeded {
                        return VerificationLevel::None;
                    }
                    let level = VerificationLevel::Runtime;
                    return if self.is_open() {
                        level.min(VerificationLevel::Compile)
                    } else {
                        level
                    };
                }
            }
        }
        let runs = test_invocations(&cmd, modified_files);
        let tests_effectively_succeeded = succeeded
            || (!runs.is_empty()
                && compound_test_subcommand_passed(&cmd, tool_output, modified_files));
        if !tests_effectively_succeeded {
            for run in runs {
                if !self.open.contains(&run) {
                    self.open.push(run);
                }
            }
            return VerificationLevel::None;
        }
        for run in &runs {
            self.open
                .retain(|failed| !test_run_clears_failed(run, failed));
        }
        let level = classify_shell_tool_call(raw_args, modified_files);
        // Runners the failure tracker does not parse (`make test`, `flutter test`, ...) still
        // earn `Test`; a passing run of any of them counts as the suite having run.
        if !runs.is_empty() || level == VerificationLevel::Test {
            self.green_since_edit = true;
        }
        if self.is_open() {
            level.min(VerificationLevel::Compile)
        } else {
            level
        }
    }

    pub fn is_open(&self) -> bool {
        !self.open.is_empty()
    }

    /// An edit invalidates every earlier green run as proof for the new code.
    pub fn note_mutation(&mut self) {
        self.green_since_edit = false;
    }

    /// True when a test command passed after the last edit of this turn.
    pub fn green_run_seen(&self) -> bool {
        self.green_since_edit
    }

    /// The still-failing commands, joined for a gate message (`cargo test; pytest`).
    pub fn describe(&self) -> String {
        self.open
            .iter()
            .map(|r| r.join(" "))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// The bilingual footer appended to an accepted answer whose verification is below Test.
/// Names any test that failed and was never re-run green.
pub fn verification_footer(level: VerificationLevel, failed: &FailedTestRuns) -> String {
    if failed.is_open() {
        return format!(
            "\n\n⚠ Doğrulama: test başarısız, aynı ya da daha geniş komutla tekrar geçmedi / Verification: a test failed and never passed again with the same or a broader command\n⚠ Hâlâ başarısız / Still failing: `{}`",
            failed.describe()
        );
    }
    let (badge_tr, badge_en) = level.display_badge_tr_en();
    format!("\n\n⚠ Doğrulama: {badge_tr} / Verification: {badge_en}")
}

/// Verification nudges allowed per turn when the evidence is actionable (a red test or a
/// suite that never ran). Without that evidence one nudge is enough.
pub const MAX_STRONG_VERIFICATION_NUDGES: usize = 2;

/// Whether the structural verification gate must stop the turn from finishing.
///
/// `suite_unrun` means the project has a detectable test suite that no test command exercised
/// after the last edit. A `Runtime` (smoke / curl / script) level does NOT satisfy it: smoke
/// runs prove the changed path, not that neighbouring tests still pass.
pub fn verification_gate_needed(
    highest: VerificationLevel,
    failed_open: bool,
    suite_unrun: bool,
) -> bool {
    highest < VerificationLevel::Test || failed_open || suite_unrun
}

/// Number of gate nudges allowed for the current evidence.
pub fn verification_nudge_allowed(nudges_sent: usize, strong_evidence: bool) -> bool {
    let cap = if strong_evidence {
        MAX_STRONG_VERIFICATION_NUDGES
    } else {
        1
    };
    nudges_sent < cap
}

/// Heuristic: does this path look like a test or fixture file?
pub fn is_test_like_path(path: &str) -> bool {
    let p = format!("/{}", path.replace('\\', "/").to_ascii_lowercase());
    let name = p.rsplit('/').next().unwrap_or("");
    p.contains("/tests/")
        || p.contains("/test/")
        || p.contains("/spec/")
        || p.contains("/__tests__/")
        || p.contains("/testdata/")
        || name.contains("_test.")
        || name.contains(".test.")
        || name.contains(".spec.")
        || name.contains("_spec.")
        || name.starts_with("test_")
        || name.starts_with("conftest")
        || [
            "test.java",
            "tests.java",
            "test.kt",
            "tests.kt",
            "tests.swift",
            "test.swift",
            "tests.cs",
            "test.cs",
            "test.php",
            "test.scala",
        ]
        .iter()
        .any(|s| name.ends_with(s))
}

/// Directories never worth scanning for tests.
fn is_skipped_dir(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "node_modules"
                | "target"
                | "vendor"
                | "dist"
                | "build"
                | "Pods"
                | "__pycache__"
                | "venv"
        )
}

/// Bounded walk: does `dir` contain a file accepted by `pred` (name, full path) within `depth`
/// levels? `budget` caps the number of directory entries visited.
fn tree_has_file(
    dir: &std::path::Path,
    depth: usize,
    budget: &mut usize,
    pred: &dyn Fn(&str, &std::path::Path) -> bool,
) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            if depth > 0
                && !is_skipped_dir(&name)
                && tree_has_file(&entry.path(), depth - 1, budget, pred)
            {
                return true;
            }
        } else if pred(&name, &entry.path()) {
            return true;
        }
    }
    false
}

fn any_file(
    dir: &std::path::Path,
    depth: usize,
    pred: &dyn Fn(&str, &std::path::Path) -> bool,
) -> bool {
    let mut budget = 4000usize;
    tree_has_file(dir, depth, &mut budget, pred)
}

fn dir_has(dir: &std::path::Path, name: &str) -> bool {
    dir.join(name).exists()
}

fn file_contains(path: &std::path::Path, needle: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|s| s.contains(needle))
}

/// The project's own test command, when declared: the `SPAVN_TEST_CMD` environment variable
/// or a one-line `.spavn/test-command` file (first non-empty, non-`#` line) in the project.
fn declared_test_command(dir: Option<&std::path::Path>) -> Option<String> {
    if let Ok(v) = std::env::var("SPAVN_TEST_CMD") {
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    let text = std::fs::read_to_string(dir?.join(".spavn").join("test-command")).ok()?;
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
}

/// Strong manifests claim the project: when one is present the walk stops there, so a stray
/// parent manifest can never hijack a nested project. The result is `Some(cmd)` when a runnable
/// suite exists and `None` when the project has none (then the gate demands nothing).
/// Returns `Err(())` when the directory has no manifest at all (keep walking up).
fn suite_for_dir(dir: &std::path::Path) -> Result<Option<String>, ()> {
    let has = |n: &str| dir_has(dir, n);
    let read = |n: &str| std::fs::read_to_string(dir.join(n)).ok();
    let mut claimed = false;
    let mut found: Option<String> = None;
    let mut claim = |hit: Option<String>| {
        claimed = true;
        if found.is_none() {
            found = hit;
        }
    };

    if declared_test_command(Some(dir)).is_some() {
        return Ok(declared_test_command(Some(dir)));
    }
    if has("go.mod") {
        claim(
            any_file(dir, 5, &|n, _| n.ends_with("_test.go")).then(|| "go test ./...".to_string()),
        );
    }
    if has("Cargo.toml") {
        let has_tests = dir_has(dir, "tests")
            || any_file(dir, 5, &|n, p| {
                n.ends_with(".rs") && file_contains(p, "#[test]")
            });
        claim(has_tests.then(|| "cargo test".to_string()));
    }
    if let Some(pkg) = read("package.json") {
        let script = serde_json::from_str::<serde_json::Value>(&pkg)
            .ok()
            .and_then(|v| v.get("scripts")?.get("test")?.as_str().map(str::to_string));
        claim(
            script
                .filter(|s| !s.contains("no test specified"))
                .map(|_| "npm test".to_string()),
        );
    }
    if has("deno.json") || has("deno.jsonc") {
        claim(
            any_file(dir, 4, &|n, _| n.contains("_test.") || n.contains(".test."))
                .then(|| "deno test".to_string()),
        );
    }
    if [
        "pyproject.toml",
        "pytest.ini",
        "setup.cfg",
        "tox.ini",
        "setup.py",
    ]
    .iter()
    .any(|m| has(m))
    {
        let py = any_file(dir, 4, &|n, _| {
            n.ends_with(".py") && (n.starts_with("test_") || n.ends_with("_test.py"))
        });
        claim(py.then(|| "python3 -m pytest".to_string()));
    }
    if has("Package.swift") {
        claim(has_dir_tests(dir, &["Tests"]).then(|| "swift test".to_string()));
    }
    if has("mix.exs") {
        claim(has_dir_tests(dir, &["test"]).then(|| "mix test".to_string()));
    }
    if has("pom.xml") {
        let cmd = if has("mvnw") {
            "./mvnw test"
        } else {
            "mvn test"
        };
        claim(dir.join("src/test").is_dir().then(|| cmd.to_string()));
    }
    if [
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
    ]
    .iter()
    .any(|m| has(m))
    {
        let cmd = if has("gradlew") {
            "./gradlew test"
        } else {
            "gradle test"
        };
        let tests = dir.join("src/test").is_dir()
            || any_file(dir, 3, &|n, p| {
                n.ends_with("Test.kt")
                    || n.ends_with("Test.java")
                    || n.ends_with("Tests.kt")
                    || p.ends_with("Test.scala")
            });
        claim(tests.then(|| cmd.to_string()));
    }
    if has("Gemfile") || has(".rspec") {
        let cmd = if has("spec") {
            Some("bundle exec rspec")
        } else if has("Rakefile") && has("test") {
            Some("bundle exec rake test")
        } else {
            None
        };
        claim(cmd.map(str::to_string));
    }
    if let Some(p) = read("pubspec.yaml") {
        let cmd = if p.contains("flutter:") && p.contains("sdk: flutter") {
            "flutter test"
        } else {
            "dart test"
        };
        claim(dir.join("test").is_dir().then(|| cmd.to_string()));
    }
    if let Some(c) = read("composer.json") {
        let has_script = serde_json::from_str::<serde_json::Value>(&c)
            .ok()
            .is_some_and(|v| v.get("scripts").and_then(|s| s.get("test")).is_some());
        let cmd = if has_script {
            Some("composer test")
        } else if has("phpunit.xml") || has("phpunit.xml.dist") {
            Some("vendor/bin/phpunit")
        } else {
            None
        };
        claim(cmd.map(str::to_string));
    }
    let dotnet_proj = std::fs::read_dir(dir).ok().is_some_and(|rd| {
        rd.flatten().any(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.ends_with(".sln") || n.ends_with(".csproj") || n.ends_with(".fsproj")
        })
    });
    if dotnet_proj {
        let tests = any_file(dir, 3, &|n, p| {
            (n.ends_with(".csproj") || n.ends_with(".fsproj"))
                && file_contains(p, "Microsoft.NET.Test.Sdk")
        });
        claim(tests.then(|| "dotnet test".to_string()));
    }
    if claimed {
        return Ok(found);
    }
    // Weak manifest: a Makefile only counts when it really has a `test` target.
    for mk in ["Makefile", "makefile", "GNUmakefile"] {
        if let Some(text) = read(mk) {
            if text
                .lines()
                .any(|l| l.starts_with("test:") || l.starts_with("test ::"))
            {
                return Ok(Some("make test".to_string()));
            }
        }
    }
    Err(())
}

fn has_dir_tests(dir: &std::path::Path, names: &[&str]) -> bool {
    names.iter().any(|n| dir.join(n).is_dir())
}

/// Files whose edits never need the test suite (docs, plain text, licences).
fn is_non_code_path(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    [
        ".md",
        ".mdx",
        ".txt",
        ".rst",
        ".adoc",
        ".png",
        ".jpg",
        ".svg",
        ".gif",
        ".lock",
        ".gitignore",
    ]
    .iter()
    .any(|e| p.ends_with(e))
}

/// The test command(s) a model should run for the project(s) the edited files belong to, or
/// `None` when no runnable suite is detected (then the gate never demands one).
///
/// For each edited local file the nearest project directory wins (the walk stops at the first
/// directory that has any build manifest), so a stray parent manifest never hijacks a nested
/// project. Remote (`host:path`) edits and docs-only edits are never second-guessed. Several
/// projects touched in one turn yield several commands joined with `; `.
pub fn suggested_test_suite_command(
    root: &std::path::Path,
    modified_files: &[String],
) -> Option<String> {
    use crate::tools::{expand_tilde, split_remote_prefix};
    let local: Vec<&String> = modified_files
        .iter()
        .filter(|f| split_remote_prefix(f).is_none())
        .collect();
    if local.is_empty() || local.iter().all(|f| is_non_code_path(f)) {
        return None;
    }
    if let Some(cmd) = declared_test_command(None) {
        return Some(cmd);
    }
    let mut cmds: Vec<String> = Vec::new();
    let mut seen: Vec<std::path::PathBuf> = Vec::new();
    for raw in local.iter().filter(|f| !is_non_code_path(f)) {
        let p = expand_tilde(raw);
        let abs = if p.is_absolute() { p } else { root.join(p) };
        let mut cur = abs.parent().map(std::path::Path::to_path_buf);
        let within_root = abs.starts_with(root);
        for _ in 0..8 {
            let Some(dir) = cur else { break };
            if seen.contains(&dir) {
                break;
            }
            match suite_for_dir(&dir) {
                Ok(found) => {
                    seen.push(dir.clone());
                    if let Some(cmd) = found {
                        let full = if dir == root {
                            cmd
                        } else {
                            format!("cd {} && {}", dir.display(), cmd)
                        };
                        if !cmds.contains(&full) {
                            cmds.push(full);
                        }
                    }
                    break;
                }
                Err(()) => {
                    if within_root && dir == root {
                        break;
                    }
                    cur = dir.parent().map(std::path::Path::to_path_buf);
                }
            }
        }
    }
    cmds.truncate(3);
    (!cmds.is_empty()).then(|| cmds.join("; "))
}

/// Text of the gate nudge sent to the model. `round` is the 0-based nudge number.
///
/// Local models tend to answer a gate with the cheapest evidence that turns it green (a smoke
/// call), or to relax a failing assertion. The message names the exact command to run and
/// forbids weakening tests.
pub fn verification_nudge_message(
    level: VerificationLevel,
    failed: &FailedTestRuns,
    suite_cmd: Option<&str>,
    edited_tests: bool,
    round: usize,
) -> String {
    use crate::config::tr_en;
    const TAIL: &str = "If the user explicitly asked not to run commands, do not run anything and clearly state what remains untested.";
    if failed.is_open() {
        let mut m = format!(
            "[SPAVN VERIFICATION GATE]: File(s) were modified, and observed verification level is: {} `{}`. Fix the cause in the code under test, then re-run that command (or a broader one) until it is green. Do NOT weaken, skip or delete tests to make them pass. If a failure predates your change, prove it (for example `git stash`, re-run, `git stash pop`) and say so explicitly.",
            tr_en(
                "bir test başarısız oldu ve aynı ya da daha geniş kapsamlı komutla tekrar yeşil çalıştırılmadı:",
                "a test failed and was never re-run green with the same or a broader command:",
            ),
            failed.describe()
        );
        if edited_tests {
            m.push_str(" You edited test files this turn: confirm none of those edits relaxed an assertion.");
        }
        if round > 0 {
            m.push_str(" This is a repeat reminder; the final answer will carry a visible warning while any test stays red.");
        }
        m.push(' ');
        m.push_str(TAIL);
        return m;
    }
    if let Some(cmd) = suite_cmd {
        return format!(
            "[SPAVN VERIFICATION GATE]: File(s) were modified, and observed verification level is: {}. A smoke or runtime check does not replace the project's test suite: it proves one path while neighbouring tests can still break. Run `{}` now and report the exact result. Fix any failure in the code under test; do not weaken tests. {}",
            tr_en(
                "yalnızca smoke/çalışma doğrulaması yapıldı, projenin test paketi hiç koşulmadı",
                "smoke/runtime check only, the project's test suite was never run after your edits",
            ),
            cmd,
            TAIL
        );
    }
    let level_desc = match level {
        VerificationLevel::None => tr_en(
            "hiçbir doğrulama yapılmadı (davranış test edilmedi)",
            "no verification check was run (behavior untested)",
        ),
        VerificationLevel::Compile => tr_en(
            "yalnızca derleme/sözdizimi kontrolü yapıldı (davranış test edilmedi)",
            "compile/syntax check only (behavior untested)",
        ),
        _ => "",
    };
    format!(
        "[SPAVN VERIFICATION GATE]: File(s) were modified, and observed verification level is: {}. Run a real test or smoke check (`bash`) for the changed behavior. {}",
        level_desc, TAIL
    )
}

/// Extra footer line when the answer is accepted although the suite never ran.
pub fn suite_unrun_footer(cmd: &str) -> String {
    format!(
        "\n⚠ Test paketi koşulmadı / Test suite never ran after the edits: `{}`",
        cmd
    )
}

/// Extracts a normalized signature for a failing tool execution to identify repeating errors.
pub fn extract_tool_error_signature(
    tool_name: &str,
    raw_args: &str,
    output: &str,
) -> Option<String> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return None;
    }
    let is_err = trimmed.starts_with("Edit error:")
        || trimmed.starts_with("Read error")
        || trimmed.starts_with("Write error")
        || trimmed.starts_with("Execution error:")
        || trimmed.starts_with("BLOCKED")
        || trimmed.contains("No such file or directory")
        || trimmed.contains("not found")
        || trimmed.contains("(exit code ");

    if !is_err {
        return None;
    }

    let target = if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw_args) {
        v.get("path")
            .or_else(|| v.get("file_path"))
            .or_else(|| v.get("command"))
            .or_else(|| v.get("cmd"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    } else {
        String::new()
    };

    let first_line = trimmed.lines().next().unwrap_or("").trim();
    let err_norm: String = first_line.chars().take(80).collect();

    Some(format!("{}:{}:{}", tool_name.trim(), target, err_norm))
}

/// Language-agnostic structural premature-stop detector.
///
/// Fires only when a model emits a trailing continuation punctuation mark (`:`, `…`, `...`)
/// without asking a question (`?`, `？`, `؟`) and without ending in a fenced code block.
pub fn is_premature_stop(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.contains('?')
        || trimmed.contains('？')
        || trimmed.contains('؟')
        || trimmed.ends_with("```")
    {
        return false;
    }
    let last_line = trimmed
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("");
    last_line.ends_with(':') || last_line.ends_with('…') || last_line.ends_with("...")
}

/// Detects when a model in CODE phase investigated files (`total_turn_steps > 0`), made zero file
/// mutations, and dumped a substantial multi-line fenced code block (or unified diff) instead of
/// calling `edit`/`write`. Completely language-agnostic.
pub fn is_phantom_code_block_stop(
    text: &str,
    phase: AgentPhase,
    total_turn_steps: usize,
    has_mutations: bool,
) -> bool {
    if phase != AgentPhase::Code || total_turn_steps == 0 || has_mutations {
        return false;
    }
    let trimmed = text.trim();
    if trimmed.contains('?') || trimmed.contains('？') || trimmed.contains('؟') {
        return false;
    }
    let mut in_fence = false;
    let mut code_lines = 0usize;
    let mut has_func_or_type_def = false;
    let mut has_unified_diff = false;
    for line in trimmed.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            code_lines += 1;
            if t.starts_with("diff --git ") || t.starts_with("@@ ") {
                has_unified_diff = true;
            }
            if t.starts_with("fn ")
                || t.starts_with("pub fn ")
                || t.starts_with("pub(crate) fn ")
                || t.starts_with("async fn ")
                || t.starts_with("func ")
                || t.starts_with("def ")
                || t.starts_with("async def ")
                || t.starts_with("class ")
                || t.starts_with("struct ")
                || t.starts_with("impl ")
                || t.starts_with("export ")
            {
                has_func_or_type_def = true;
            }
        }
    }
    has_unified_diff || (has_func_or_type_def && code_lines >= 6)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escalate_only_when_local_and_repeat_threshold_reached() {
        assert!(should_escalate_to_cloud(true, MAX_REPEATS_BEFORE_ESCALATE));
        assert!(!should_escalate_to_cloud(
            true,
            MAX_REPEATS_BEFORE_ESCALATE - 1
        ));
        // A single repeat (below threshold) must NOT escalate.
        assert!(!should_escalate_to_cloud(true, 1));
        // Cloud endpoints never re-escalate (already cloud).
        assert!(!should_escalate_to_cloud(false, 99));
    }

    #[test]
    fn turn_start_shake_threshold_scales_by_tier_for_prefix_cache() {
        // Local scales dynamically (55% clamped to 12k..48k)
        assert_eq!(
            turn_start_shake_threshold(true, false, 16_384),
            LOCAL_SHAKE_MIN_TOKENS
        );
        assert_eq!(turn_start_shake_threshold(true, false, 32_768), 18_022);
        assert_eq!(turn_start_shake_threshold(true, false, 65_536), 36_044);
        assert_eq!(
            turn_start_shake_threshold(true, false, 131_072),
            LOCAL_SHAKE_MAX_TOKENS
        );
        assert_eq!(
            turn_start_shake_threshold(true, false, 0),
            FIRST_TURN_SHAKE_TOKENS
        );
        // Free stays tight at 32k; all paid cloud models scale purely by max_ctx_tokens
        assert_eq!(
            turn_start_shake_threshold(false, true, 1_000_000),
            FREE_TURN_SHAKE_TOKENS
        );
        assert_eq!(
            turn_start_shake_threshold(false, false, 1_000_000),
            HIGH_CONTEXT_TURN_SHAKE_TOKENS
        );
        assert_eq!(
            turn_start_shake_threshold(false, false, 200_000),
            STANDARD_CLOUD_TURN_SHAKE_TOKENS
        );
    }

    #[test]
    fn tier_cap_selects_by_cost_tier_and_context() {
        assert_eq!(tier_token_cap(true, 120_000), FREE_TOKEN_CAP);
        assert_eq!(tier_token_cap(true, 1_000_000), FREE_TOKEN_CAP);
        assert_eq!(
            tier_token_cap(false, HIGH_CONTEXT_THRESHOLD),
            HIGH_CONTEXT_TOKEN_CAP
        );
        assert_eq!(
            tier_token_cap(false, HIGH_CONTEXT_THRESHOLD + 1),
            HIGH_CONTEXT_TOKEN_CAP
        );
        assert_eq!(tier_token_cap(false, 200_000), STANDARD_TOKEN_CAP);
    }
    #[test]
    fn compact_threshold_is_ratio_capped_by_tier_cap() {
        // 1M context * 80% = 800k, but standard tier caps at 120k.
        assert_eq!(
            hard_compact_threshold(1_000_000, STANDARD_TOKEN_CAP),
            STANDARD_TOKEN_CAP
        );
        // 500k context * 80% = 400k, high-context tier caps at 240k.
        assert_eq!(
            hard_compact_threshold(500_000, HIGH_CONTEXT_TOKEN_CAP),
            HIGH_CONTEXT_TOKEN_CAP
        );
        // Small context: ratio dominates (no cap hit).
        assert_eq!(hard_compact_threshold(100_000, STANDARD_TOKEN_CAP), 80_000);
    }

    #[test]
    fn full_compact_respects_turn_position_and_limits() {
        let thr = 80_000;
        // Turn start: token threshold triggers.
        assert!(should_full_compact(0, 90_000, 10, thr));
        // Turn start: soft message-count limit triggers even below the token threshold.
        assert!(should_full_compact(
            0,
            10_000,
            MESSAGE_COUNT_SOFT_LIMIT + 1,
            thr
        ));
        // Turn start: both limits low → no compaction.
        assert!(!should_full_compact(0, 10_000, 10, thr));
        // Mid-turn: only the token threshold can trigger (soft count limit ignored).
        assert!(should_full_compact(
            5,
            90_000,
            MESSAGE_COUNT_SOFT_LIMIT + 1,
            thr
        ));
        assert!(!should_full_compact(
            5,
            10_000,
            MESSAGE_COUNT_SOFT_LIMIT + 1,
            thr
        ));
    }

    #[test]
    fn mid_turn_token_overflow_compacts_even_with_few_messages() {
        let thr = 80_000;
        // An 18 MB tool result lands mid-turn while `messages.len()` is 6 (below the hard count
        // limit): the token gate must fire on its own, otherwise the session never compacts again.
        assert!(should_full_compact(1, 4_500_000, 6, thr));
        assert!(!should_full_compact(1, 10_000, 6, thr));
    }

    #[test]
    fn compact_prune_budget_uses_fallback_then_ratio() {
        // Unknown context → fixed fallback.
        assert_eq!(compact_prune_budget(0), COMPACT_PRUNE_BUDGET_FALLBACK);
        // 200k * 25% = 50k, within the clamp range.
        assert_eq!(compact_prune_budget(200_000), 50_000);
        // Tiny context clamps up to the minimum.
        assert_eq!(compact_prune_budget(8_000), COMPACT_PRUNE_BUDGET_MIN);
        // Huge context clamps down to the maximum.
        assert_eq!(compact_prune_budget(1_000_000), COMPACT_PRUNE_BUDGET_MAX);
    }

    #[test]
    fn recovery_gate_retries_are_capped() {
        assert!(length_stop_allowed(0));
        assert!(length_stop_allowed(MAX_LENGTH_STOP_RETRIES - 1));
        assert!(!length_stop_allowed(MAX_LENGTH_STOP_RETRIES));

        assert!(empty_stop_allowed(0));
        assert!(!empty_stop_allowed(MAX_EMPTY_STOP_RETRIES));

        assert!(premature_stop_allowed(0));
        assert!(!premature_stop_allowed(MAX_PREMATURE_STOP_RETRIES));

        assert!(verify_rounds_allowed(0));
        assert!(!verify_rounds_allowed(MAX_VERIFY_ROUNDS));
    }

    #[test]
    fn premature_stop_is_structural_and_language_agnostic() {
        for yes in [
            "Next step:",
            "Adım 1:",
            "次のステップ:",
            "Working on it...",
            "Devam ediyorum…",
        ] {
            assert!(is_premature_stop(yes), "expected premature stop for: {yes}");
        }
        for no in [
            "Done. All changes applied.",
            "Tamamlandı.",
            "What should I prioritize next?",
            "次に何をしますか？",
            "هل تريد المتابعة؟",
            "```\nfn main() {}\n```",
            "",
        ] {
            assert!(
                !is_premature_stop(no),
                "expected NO premature stop for: {no}"
            );
        }
    }

    #[test]
    fn phantom_code_block_detection_requires_investigation_and_mutations() {
        // No investigation steps → not a dump.
        let short = r#"```rust
fn main() {}"#;
        assert!(!is_phantom_code_block_stop(
            short,
            AgentPhase::Code,
            0,
            false
        ));

        // Investigation + mutations → real edit, not a phantom dump.
        let dump = r#"```rust
fn compute(x: i32) -> i32 {
    x * 2 + 1
}

fn main() {
    println!("{}", compute(42));
}
"#;
        assert!(!is_phantom_code_block_stop(dump, AgentPhase::Code, 5, true));

        // Investigation, zero mutations, fence with signature → phantom dump.
        assert!(is_phantom_code_block_stop(dump, AgentPhase::Code, 3, false));
    }

    #[test]
    fn phantom_code_block_detection_ignores_questions_and_unclosed_fences() {
        // A question is never a dump.
        let q = "Should I refactor the module?";
        assert!(!is_phantom_code_block_stop(q, AgentPhase::Code, 2, false));

        // An open fence without a signature is not a dump.
        let open = r#"```rust
let x = 1;
"#;
        assert!(!is_phantom_code_block_stop(
            open,
            AgentPhase::Code,
            2,
            false
        ));

        // A closed illustrative snippet without fn/def/class/struct definitions is NOT a phantom dump.
        let snippet = r#"Here is how the table cell is written:
```python
for k, text in enumerate(value.get('lines') or [value['text']]):
    paragraph = cell.paragraphs[0] if k == 0 else cell.add_paragraph()
    run = paragraph.add_run(text)
    if value.get('bold'):
        run.bold = True
    set_size(run, size)
```
"#;
        assert!(!is_phantom_code_block_stop(
            snippet,
            AgentPhase::Code,
            4,
            false
        ));
    }

    #[test]
    fn verification_level_ordering_and_display() {
        assert!(VerificationLevel::None < VerificationLevel::Compile);
        assert!(VerificationLevel::Compile < VerificationLevel::Test);
        assert!(VerificationLevel::Test < VerificationLevel::Runtime);

        assert_eq!(VerificationLevel::None.as_str(), "None");
        assert_eq!(VerificationLevel::Compile.as_str(), "Compile");
        assert_eq!(VerificationLevel::Test.as_str(), "Test");
        assert_eq!(VerificationLevel::Runtime.as_str(), "Runtime");

        let (tr, en) = VerificationLevel::Compile.display_badge_tr_en();
        assert!(tr.contains("yalnızca derleme"));
        assert!(en.contains("compile only"));
    }

    #[test]
    fn failed_test_is_only_cleared_by_the_same_or_a_broader_green_run() {
        let mods: [String; 0] = [];
        let call = |cmd: &str| serde_json::json!({ "command": cmd }).to_string();
        let mut runs = FailedTestRuns::default();

        assert_eq!(
            runs.observe(&call("cargo test 2>&1 | tail -5"), false, &mods),
            VerificationLevel::None
        );
        // A green narrower subset does not prove the failing suite passes.
        assert_eq!(
            runs.observe(&call("cargo test parser"), true, &mods),
            VerificationLevel::Compile
        );
        assert!(runs.is_open());
        assert_eq!(runs.describe(), "cargo test");
        // Nor does a runtime smoke while the failure stays open.
        assert_eq!(
            runs.observe(&call("cargo run -- --help"), true, &mods),
            VerificationLevel::Compile
        );
        // Re-running the failed command green clears it.
        assert_eq!(
            runs.observe(&call("cd crate && cargo test"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // A broader green run clears a narrower failure.
        runs.observe(&call("pytest tests/test_a.py -k slow"), false, &mods);
        assert_eq!(
            runs.observe(&call("pytest"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Non-test failures never open the ledger.
        runs.observe(&call("ls missing"), false, &mods);
        assert!(!runs.is_open());

        // Runner display/target flags (--lib, --nocapture, --) normalize so full suite clears filtered runs.
        runs.observe(
            &call("cargo test --manifest-path Cargo.toml -- --nocapture mask_secret_preview"),
            false,
            &mods,
        );
        runs.observe(
            &call("cargo test --manifest-path Cargo.toml hud::pickers::menu_tests"),
            false,
            &mods,
        );
        assert_eq!(
            runs.observe(
                &call("cargo test --manifest-path Cargo.toml --lib"),
                true,
                &mods
            ),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // 1. Wrappers (`nohup`, `timeout 240`, `--release`) normalize so a plain `cargo test` clears them.
        runs.observe(
            &call("nohup timeout 240 cargo test --release"),
            false,
            &mods,
        );
        assert!(runs.is_open());
        assert_eq!(runs.describe(), "cargo test");
        assert_eq!(
            runs.observe(&call("cargo test"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // 2. Quoted strings, heredocs, git commit messages, and inline Python/Rust snippets
        // containing `#[cfg(test)]` or `cargo test` never poison FailedTestRuns.
        runs.observe(
            &call(
                "python3 -c 's = \"} } #[cfg(test)] mod en { cargo test }\"; raise SystemExit(1)'",
            ),
            false,
            &mods,
        );
        assert!(!runs.is_open());
        runs.observe(
            &call("git commit -m \"fix cargo test && pytest\" && git push origin main --tags"),
            false,
            &mods,
        );
        assert!(!runs.is_open());
        runs.observe(
            &serde_json::json!({
                "lang": "py",
                "command": "# } } #[cfg(test)] mod en\n# cargo test\nraise RuntimeError('boom')"
            })
            .to_string(),
            false,
            &mods,
        );
        assert!(!runs.is_open());

        // 3. Compound command where `cargo test` passes (`test result: ok.`) and a subsequent
        // non-test command (`git push`) fails clears open `cargo test` and earns VerificationLevel::Test.
        runs.observe(&call("cargo test --quiet"), false, &mods);
        assert!(runs.is_open());
        let compound_out = "running 342 tests\ntest result: ok. 339 passed; 0 failed; 3 ignored\n! [rejected] v0.1.0 -> v0.1.0 (already exists)\n(exit code 1)";
        assert_eq!(
            runs.observe_with_output(
                &call("cargo test --quiet && cargo build --release && git push origin main --tags"),
                false,
                compound_out,
                &mods,
            ),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // 4. Exact Telya scenario: `node --import tsx --test src/emaTts.test.ts src/managerClosing.test.ts src/voxlockClient.test.ts`
        // fails, and later either `node --import tsx --test src/**/*.test.ts` (glob) or `npm test` (full suite) passes.
        // Meanwhile, a narrower single-file run (`node --import tsx --test src/emaTts.test.ts`) or a different ecosystem
        // (`cargo test`) must NOT clear the open multi-file JS/TS failure.
        runs.observe(
            &call("node --import tsx --test src/emaTts.test.ts src/managerClosing.test.ts src/voxlockClient.test.ts"),
            false,
            &mods,
        );
        assert!(runs.is_open());
        // Narrower single-file run does NOT clear multi-file failure
        assert_eq!(
            runs.observe(
                &call("node --import tsx --test src/emaTts.test.ts"),
                true,
                &mods
            ),
            VerificationLevel::Compile
        );
        assert!(runs.is_open());
        // Cross-ecosystem full suite (`cargo test`) does NOT clear JS/TS failure
        assert_eq!(
            runs.observe(&call("cargo test"), true, &mods),
            VerificationLevel::Compile
        );
        assert!(runs.is_open());
        // Glob-based full suite (`node --import tsx --test src/**/*.test.ts`) DOES clear it
        assert_eq!(
            runs.observe(
                &call("node --import tsx --test src/**/*.test.ts"),
                true,
                &mods
            ),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Re-open and verify `npm run build && node --test dist/src/voxlockClient.test.js && npm test` clears it
        runs.observe(
            &call("node --import tsx --test src/emaTts.test.ts src/managerClosing.test.ts src/voxlockClient.test.ts"),
            false,
            &mods,
        );
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(
                &call("npm run build && node --test dist/src/voxlockClient.test.js && npm test"),
                true,
                &mods
            ),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Boundary: if full `npm test` fails, a narrower single-file `node --import tsx --test src/emaTts.test.ts`
        // must NOT clear `npm test`.
        runs.observe(&call("npm test"), false, &mods);
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(
                &call("node --import tsx --test src/emaTts.test.ts"),
                true,
                &mods
            ),
            VerificationLevel::Compile
        );
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(&call("npm test"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // 5. Multiline shell line-continuations (`&& \` and `ENV=val \`) must not leak `\`
        // tokens into FailedTestRuns and must clear cleanly on matching or full-suite green runs.
        runs.observe(
            &call(
                "cd /repo && \\\ncargo test --lib tools::search -- --nocapture && \\\ncargo test --lib remote_live_search_and_glob -- --ignored --nocapture",
            ),
            false,
            &mods,
        );
        assert!(runs.is_open());
        assert!(
            !runs.describe().contains('\\'),
            "line continuation leaked into describe: {}",
            runs.describe()
        );
        assert_eq!(
            runs.describe(),
            "cargo test tools::search; cargo test remote_live_search_and_glob --ignored"
        );
        // Re-running the ignored test with multiline env vars clears the ignored failure
        assert_eq!(
            runs.observe(
                &call(
                    "SPAVN_REMOTE_TEST_HOST=server \\\nSPAVN_REMOTE_TEST_DIR=/home/u/hub \\\ncargo test --lib remote_live_search_and_glob -- --ignored --nocapture",
                ),
                true,
                &mods,
            ),
            VerificationLevel::Compile
        );
        assert_eq!(runs.describe(), "cargo test tools::search");
        // Re-running tools::search clears the remaining failure cleanly
        assert_eq!(
            runs.observe(&call("cargo test --lib tools::search"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Full-suite `cargo test` also clears a multiline `&& \` failure in one shot
        runs.observe(
            &call("cd /repo && \\\ncargo test --lib tools::search"),
            false,
            &mods,
        );
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(&call("cargo test"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // 6. Go test non-narrowing flags (-race, -count=1, -v, -timeout 60s) normalize so full-suite
        // `go test -race -count=1 -v ./...` clears a narrower `-run '...' .` failure, while narrower
        // runs (-run, -short, or `.` against `./...`) do NOT falsely clear a broader failure.
        runs.observe(
            &call("go test -race -count=1 -v -run 'Test(NullJSONBody|StealthToolNameTriple)' ."),
            false,
            &mods,
        );
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(&call("go test -race -count=1 -v ./..."), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Same-package unfiltered `go test .` clears a `-run` filtered `.` failure
        runs.observe(&call("go test -race -v -run TestFoo ."), false, &mods);
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(
                &call("go test -race -count 1 -timeout 60s -v ."),
                true,
                &mods
            ),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Boundary: broader `./...` failure must NOT be cleared by `-run`, `-short`, or `.`
        runs.observe(&call("go test -race -count=1 ./..."), false, &mods);
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(
                &call("go test -race -count=1 -v -run TestFoo ./..."),
                true,
                &mods
            ),
            VerificationLevel::Compile
        );
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(&call("go test -race -short ./..."), true, &mods),
            VerificationLevel::Compile
        );
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(&call("go test -race -v ."), true, &mods),
            VerificationLevel::Compile
        );
        assert!(runs.is_open());
        // Full `./...` with non-narrowing flags clears it
        assert_eq!(
            runs.observe(&call("go test -race -count=1 -v ./..."), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // 7. Pytest / Vitest non-narrowing flags (-v, --tb=short, --reporter=verbose) normalize
        runs.observe(&call("pytest tests/test_a.py -k slow"), false, &mods);
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(&call("pytest -v --tb=short"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        runs.observe(&call("vitest run src/foo.test.ts"), false, &mods);
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(&call("vitest run --reporter=verbose"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());
    }

    #[test]
    fn per_ecosystem_test_normalization_and_scope_clearing() {
        let mods: [String; 0] = [];
        let call = |cmd: &str| serde_json::json!({ "command": cmd }).to_string();
        let mut runs = FailedTestRuns::default();

        // Rust: `-p` is package-narrowing (NEVER stripped like Go's `-p`), `--package=X` normalizes to `-p X`.
        runs.observe(
            &call("cargo test -p core_crate parser -- --nocapture"),
            false,
            &mods,
        );
        assert!(runs.is_open());
        assert_eq!(runs.describe(), "cargo test -p core_crate parser");
        // Different crate does NOT clear core_crate failure
        assert_eq!(
            runs.observe(&call("cargo test -p other_crate"), true, &mods),
            VerificationLevel::Compile
        );
        assert!(runs.is_open());
        // Same crate via `--package=core_crate` with non-narrowing flags DOES clear it
        assert_eq!(
            runs.observe(
                &call("cargo test --package=core_crate -- --test-threads=1 --nocapture"),
                true,
                &mods
            ),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Rust full-suite (`--workspace`, `--test-threads 2`, `--jobs 4`) clears any crate failure
        runs.observe(&call("cargo test -p core_crate parser"), false, &mods);
        assert_eq!(
            runs.observe(
                &call("cargo test --workspace --all-targets --jobs 4 -- --test-threads 2"),
                true,
                &mods
            ),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Rust nextest full-suite with non-narrowing flags clears filtered nextest failure
        runs.observe(&call("cargo nextest run -E 'test(foo)'"), false, &mods);
        assert_eq!(
            runs.observe(
                &call("cargo nextest run --status-level=pass --no-fail-fast"),
                true,
                &mods
            ),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Python: `pytest tests/test_a.py` clears `tests/test_a.py::test_slow`, `-rA -s -v` normalize
        runs.observe(
            &call("pytest -v -s -rA tests/test_a.py::test_slow"),
            false,
            &mods,
        );
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(&call("pytest -v --tb=short tests/test_a.py"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());
        // Directory run clears file failure inside that directory
        runs.observe(&call("pytest tests/test_a.py"), false, &mods);
        assert_eq!(
            runs.observe(&call("pytest -q tests/"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Swift
        runs.observe(&call("swift test --filter AuthTests"), false, &mods);
        assert_eq!(
            runs.observe(&call("swift test --parallel -v"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // C/C++ CTest
        runs.observe(&call("ctest -R auth --output-on-failure"), false, &mods);
        assert_eq!(
            runs.observe(&call("ctest --output-on-failure -j4"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Elixir: file run clears line-scoped failure
        runs.observe(&call("mix test test/auth_test.exs:42"), false, &mods);
        assert_eq!(
            runs.observe(&call("mix test test/auth_test.exs --trace"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // JVM (Maven + Gradle)
        runs.observe(&call("mvn test -Dtest=AuthTest"), false, &mods);
        assert_eq!(
            runs.observe(&call("mvn test -q -B"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        runs.observe(&call("./gradlew test --tests AuthTest"), false, &mods);
        assert_eq!(
            runs.observe(&call("./gradlew test --rerun-tasks --info"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Ruby RSpec: file run clears line-scoped failure
        runs.observe(
            &call("bundle exec rspec spec/auth_spec.rb:18"),
            false,
            &mods,
        );
        assert_eq!(
            runs.observe(
                &call("bundle exec rspec spec/auth_spec.rb --format documentation"),
                true,
                &mods
            ),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // .NET
        runs.observe(&call("dotnet test --filter AuthTests"), false, &mods);
        assert_eq!(
            runs.observe(&call("dotnet test --no-build -v minimal"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Denylist guarantee: unknown / future flags never break full-suite clearing
        runs.observe(&call("go test -run TestFoo ."), false, &mods);
        assert_eq!(
            runs.observe(
                &call("go test -trimpath -buildvcs=false -unknown-future-flag=1 ./..."),
                true,
                &mods
            ),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        runs.observe(&call("cargo test parser"), false, &mods);
        assert_eq!(
            runs.observe(&call("cargo test --timings --future-flag"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        runs.observe(&call("pytest tests/test_a.py -k slow"), false, &mods);
        assert_eq!(
            runs.observe(
                &call("pytest --strict-markers --randomly-seed=42"),
                true,
                &mods
            ),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        // Denylist safety: narrowing flags in `=val` or standalone form NEVER clear a full-suite failure
        runs.observe(&call("go test ./..."), false, &mods);
        assert_eq!(
            runs.observe(&call("go test -run=TestFoo -tags=unit ./..."), true, &mods),
            VerificationLevel::Compile
        );
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(&call("go test -trimpath ./..."), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());

        runs.observe(&call("cargo test"), false, &mods);
        assert_eq!(
            runs.observe(&call("cargo test --doc"), true, &mods),
            VerificationLevel::Compile
        );
        assert!(runs.is_open());
        assert_eq!(
            runs.observe(&call("cargo test --timings"), true, &mods),
            VerificationLevel::Test
        );
        assert!(!runs.is_open());
    }

    #[test]
    fn classify_verification_command_representative_and_compounds() {
        let no_mods: [String; 0] = [];
        assert_eq!(
            classify_verification_command("cargo check", &no_mods),
            VerificationLevel::Compile
        );
        assert_eq!(
            classify_verification_command("cargo test", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("npx tsx --test a.ts && npm run build", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("ls", &no_mods),
            VerificationLevel::None
        );
        assert_eq!(
            classify_verification_command("cargo clippy --workspace", &no_mods),
            VerificationLevel::Compile
        );
        assert_eq!(
            classify_verification_command("cargo build --release", &no_mods),
            VerificationLevel::Compile
        );
        assert_eq!(
            classify_verification_command("tsc --noEmit", &no_mods),
            VerificationLevel::Compile
        );
        assert_eq!(
            classify_verification_command("go vet ./...", &no_mods),
            VerificationLevel::Compile
        );
        assert_eq!(
            classify_verification_command("go build ./...", &no_mods),
            VerificationLevel::Compile
        );
        assert_eq!(
            classify_verification_command("python3 -m py_compile foo.py", &no_mods),
            VerificationLevel::Compile
        );
        assert_eq!(
            classify_verification_command("node --check server.js", &no_mods),
            VerificationLevel::Compile
        );
        assert_eq!(
            classify_verification_command("pytest tests/", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("go test ./...", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("npm test", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("pnpm test", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("yarn test", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("bun test", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("vitest run", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("jest", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("node --test test.js", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("deno test", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("swift test", &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_verification_command("curl -s http://localhost:8080/health", &no_mods),
            VerificationLevel::Runtime
        );
        assert_eq!(
            classify_verification_command("python3 main.py", &no_mods),
            VerificationLevel::Runtime
        );
        assert_eq!(
            classify_verification_command("node server.js", &no_mods),
            VerificationLevel::Runtime
        );
        assert_eq!(
            classify_verification_command("cargo run --bin app", &no_mods),
            VerificationLevel::Runtime
        );
        assert_eq!(
            classify_verification_command("./target/debug/mybin", &no_mods),
            VerificationLevel::Runtime
        );
        assert_eq!(
            classify_verification_command("npm run smoke", &no_mods),
            VerificationLevel::Runtime
        );
        assert_eq!(
            classify_verification_command("git status", &no_mods),
            VerificationLevel::None
        );
        assert_eq!(
            classify_verification_command("cat README.md", &no_mods),
            VerificationLevel::None
        );
    }

    #[test]
    fn classify_shell_tool_call_json_and_smoke_label() {
        let no_mods: [String; 0] = [];
        assert_eq!(
            classify_shell_tool_call(r#"{"cmd":"cargo check"}"#, &no_mods),
            VerificationLevel::Compile
        );
        assert_eq!(
            classify_shell_tool_call(r#"{"command":"cargo test"}"#, &no_mods),
            VerificationLevel::Test
        );
        assert_eq!(
            classify_shell_tool_call(r#"{"command":"python3 script.py","smoke":true}"#, &no_mods),
            VerificationLevel::Runtime
        );
        assert_eq!(
            classify_shell_tool_call(r#"{"command":"./run.sh","label":"smoke"}"#, &no_mods),
            VerificationLevel::Runtime
        );
    }

    #[test]
    fn loop_guard_state_machine_thresholds() {
        assert_eq!(evaluate_loop_guard(0), LoopGuardDecision::Allow);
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
        assert_eq!(evaluate_loop_guard(10), LoopGuardDecision::StopTurn);
    }

    #[test]
    fn extract_tool_error_signature_identifies_repeating_failures() {
        let sig = extract_tool_error_signature(
            "read",
            r#"{"path":"foo.rs"}"#,
            "Read error: No such file or directory",
        );
        assert_eq!(
            sig.as_deref(),
            Some("read:foo.rs:Read error: No such file or directory")
        );

        let sig2 = extract_tool_error_signature(
            "edit",
            r#"{"path":"bar.rs"}"#,
            "Edit error: Old text not found",
        );
        assert_eq!(
            sig2.as_deref(),
            Some("edit:bar.rs:Edit error: Old text not found")
        );

        let ok = extract_tool_error_signature("read", r#"{"path":"foo.rs"}"#, "fn main() {}");
        assert!(ok.is_none());
    }

    #[test]
    fn adaptive_reasoning_scales_from_low_to_high_on_failures() {
        assert_eq!(
            select_adaptive_reasoning_effort(false, 0, 0, false, 0),
            "low"
        );
        assert_eq!(
            select_adaptive_reasoning_effort(false, 0, 0, true, 1),
            "medium"
        );
        assert_eq!(
            select_adaptive_reasoning_effort(false, 0, 0, false, 3),
            "medium"
        );
        assert_eq!(
            select_adaptive_reasoning_effort(true, 0, 0, true, 1),
            "high"
        );
        assert_eq!(
            select_adaptive_reasoning_effort(false, 2, 0, false, 1),
            "high"
        );
        assert_eq!(
            select_adaptive_reasoning_effort(false, 0, 2, false, 1),
            "high"
        );
    }

    #[test]
    fn escalation_triggers_on_repeated_test_failures() {
        assert!(!should_escalate_for_stuck_or_failures(true, 0, 1));
        assert!(should_escalate_for_stuck_or_failures(true, 0, 2));
        assert!(!should_escalate_for_stuck_or_failures(false, 5, 5));
    }

    #[test]
    fn smoke_run_does_not_satisfy_the_gate_when_a_suite_exists() {
        use VerificationLevel::*;
        assert!(verification_gate_needed(Runtime, false, true));
        assert!(!verification_gate_needed(Runtime, false, false));
        assert!(!verification_gate_needed(Test, false, false));
        assert!(verification_gate_needed(Test, true, false));
        assert!(verification_gate_needed(Compile, false, false));
        assert!(verification_gate_needed(None, false, false));
    }

    #[test]
    fn strong_evidence_gets_two_nudges_weak_gets_one() {
        assert!(verification_nudge_allowed(0, false));
        assert!(!verification_nudge_allowed(1, false));
        assert!(verification_nudge_allowed(1, true));
        assert!(!verification_nudge_allowed(2, true));
    }

    #[test]
    fn green_test_run_is_tracked_until_the_next_edit_and_smoke_never_counts() {
        let mods: [String; 0] = [];
        let call = |cmd: &str| serde_json::json!({ "command": cmd }).to_string();
        let mut runs = FailedTestRuns::default();
        assert!(!runs.green_run_seen());
        runs.observe(&call("curl -s localhost:8990/api/search"), true, &mods);
        assert!(!runs.green_run_seen(), "smoke is not a test run");
        runs.observe(&call("go test ./..."), true, &mods);
        assert!(runs.green_run_seen());
        runs.note_mutation();
        assert!(!runs.green_run_seen());
        runs.observe(&call("go test ./..."), false, &mods);
        assert!(!runs.green_run_seen(), "a red run is not green");
        assert!(runs.is_open());
    }

    #[test]
    fn test_like_paths_are_recognised() {
        for p in [
            "pkg/discovery/edge_test.go",
            "src/a.test.ts",
            "src/a.spec.js",
            "tests/x.rs",
            "app/test_models.py",
            "pkg/testdata/a.json",
        ] {
            assert!(is_test_like_path(p), "{p}");
        }
        for p in ["pkg/discovery/discovery.go", "src/main.rs", "latest.py"] {
            assert!(!is_test_like_path(p), "{p}");
        }
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("spavn-vgate-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn project(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let d = scratch(name);
        for (rel, body) in files {
            let p = d.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        d
    }

    fn suggest(dir: &std::path::Path, edited: &[&str]) -> Option<String> {
        let files: Vec<String> = edited
            .iter()
            .map(|e| dir.join(e).to_string_lossy().to_string())
            .collect();
        suggested_test_suite_command(dir, &files)
    }

    #[test]
    fn suite_detection_covers_every_supported_ecosystem() {
        let cases: Vec<(&str, Vec<(&str, &str)>, &str, Option<&str>)> = vec![
            (
                "go",
                vec![("go.mod", "module x\n"), ("a.go", ""), ("a_test.go", "")],
                "a.go",
                Some("go test ./..."),
            ),
            (
                "go-no-tests",
                vec![("go.mod", "module x\n"), ("a.go", "")],
                "a.go",
                None,
            ),
            (
                "rs",
                vec![
                    ("Cargo.toml", "[package]\n"),
                    ("src/lib.rs", "#[test] fn t(){}"),
                ],
                "src/lib.rs",
                Some("cargo test"),
            ),
            (
                "rs-none",
                vec![("Cargo.toml", "[package]\n"), ("src/lib.rs", "fn a(){}")],
                "src/lib.rs",
                None,
            ),
            (
                "npm",
                vec![
                    ("package.json", r#"{"scripts":{"test":"vitest run"}}"#),
                    ("a.ts", ""),
                ],
                "a.ts",
                Some("npm test"),
            ),
            (
                "npm-placeholder",
                vec![
                    (
                        "package.json",
                        r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
                    ),
                    ("a.ts", ""),
                ],
                "a.ts",
                None,
            ),
            (
                "py",
                vec![
                    ("pyproject.toml", "[project]\n"),
                    ("m.py", ""),
                    ("tests/test_m.py", ""),
                ],
                "m.py",
                Some("python3 -m pytest"),
            ),
            (
                "py-none",
                vec![("pyproject.toml", "[project]\n"), ("m.py", "")],
                "m.py",
                None,
            ),
            (
                "swift",
                vec![
                    ("Package.swift", ""),
                    ("Sources/a.swift", ""),
                    ("Tests/aTests.swift", ""),
                ],
                "Sources/a.swift",
                Some("swift test"),
            ),
            (
                "elixir",
                vec![("mix.exs", ""), ("lib/a.ex", ""), ("test/a_test.exs", "")],
                "lib/a.ex",
                Some("mix test"),
            ),
            (
                "maven",
                vec![
                    ("pom.xml", ""),
                    ("src/main/A.java", ""),
                    ("src/test/ATest.java", ""),
                ],
                "src/main/A.java",
                Some("mvn test"),
            ),
            (
                "maven-wrapper",
                vec![
                    ("pom.xml", ""),
                    ("mvnw", ""),
                    ("src/main/A.java", ""),
                    ("src/test/ATest.java", ""),
                ],
                "src/main/A.java",
                Some("./mvnw test"),
            ),
            (
                "gradle",
                vec![
                    ("build.gradle.kts", ""),
                    ("gradlew", ""),
                    ("src/main/A.kt", ""),
                    ("src/test/ATest.kt", ""),
                ],
                "src/main/A.kt",
                Some("./gradlew test"),
            ),
            (
                "ruby",
                vec![("Gemfile", ""), ("lib/a.rb", ""), ("spec/a_spec.rb", "")],
                "lib/a.rb",
                Some("bundle exec rspec"),
            ),
            (
                "dart",
                vec![
                    ("pubspec.yaml", "name: x\n"),
                    ("lib/a.dart", ""),
                    ("test/a_test.dart", ""),
                ],
                "lib/a.dart",
                Some("dart test"),
            ),
            (
                "flutter",
                vec![
                    (
                        "pubspec.yaml",
                        "dependencies:\n  flutter:\n    sdk: flutter\n",
                    ),
                    ("lib/a.dart", ""),
                    ("test/a_test.dart", ""),
                ],
                "lib/a.dart",
                Some("flutter test"),
            ),
            (
                "php",
                vec![
                    ("composer.json", r#"{"scripts":{"test":"phpunit"}}"#),
                    ("src/A.php", ""),
                ],
                "src/A.php",
                Some("composer test"),
            ),
            (
                "dotnet",
                vec![
                    ("App.sln", ""),
                    (
                        "T/T.csproj",
                        "<PackageReference Include=\"Microsoft.NET.Test.Sdk\" />",
                    ),
                    ("A.cs", ""),
                ],
                "A.cs",
                Some("dotnet test"),
            ),
            (
                "make",
                vec![("Makefile", "all:\n\tcc a.c\ntest:\n\t./t\n"), ("a.c", "")],
                "a.c",
                Some("make test"),
            ),
            (
                "make-no-target",
                vec![("Makefile", "all:\n\tcc a.c\n"), ("a.c", "")],
                "a.c",
                None,
            ),
            ("no-manifest", vec![("a.sh", "")], "a.sh", None),
        ];
        for (name, files, edited, want) in cases {
            let d = project(name, &files);
            let got = suggest(&d, &[edited]);
            assert_eq!(got.as_deref(), want, "{name}");
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn declared_command_file_overrides_detection_and_docs_are_exempt() {
        let d = project(
            "declared",
            &[
                ("a.xyz", ""),
                (".spavn/test-command", "# comment\n\nzig build test\n"),
                ("README.md", ""),
            ],
        );
        assert_eq!(suggest(&d, &["a.xyz"]).as_deref(), Some("zig build test"));
        assert_eq!(
            suggest(&d, &["README.md"]),
            None,
            "docs-only edits need no suite"
        );
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn several_projects_in_one_turn_yield_several_commands_and_remote_is_ignored() {
        let d = project(
            "multi",
            &[
                ("api/go.mod", "module x\n"),
                ("api/a.go", ""),
                ("api/a_test.go", ""),
                ("web/package.json", r#"{"scripts":{"test":"jest"}}"#),
                ("web/a.ts", ""),
            ],
        );
        let cmd = suggest(&d, &["api/a.go", "web/a.ts"]).unwrap();
        assert!(
            cmd.contains("api && go test ./...") && cmd.contains("web && npm test"),
            "{cmd}"
        );
        let remote = vec!["m2:~/apps/x/a.go".to_string()];
        assert_eq!(suggested_test_suite_command(&d, &remote), None);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn unparsed_runners_still_count_as_a_green_suite_run() {
        let mods: [String; 0] = [];
        let call = |cmd: &str| serde_json::json!({ "command": cmd }).to_string();
        for cmd in [
            "make test",
            "flutter test",
            "composer test",
            "bazel test //...",
        ] {
            let mut runs = FailedTestRuns::default();
            runs.observe(&call(cmd), true, &mods);
            assert!(runs.green_run_seen(), "{cmd}");
        }
    }

    #[test]
    fn nudge_names_the_command_and_forbids_weakening_tests() {
        let mods: [String; 0] = [];
        let call = |cmd: &str| serde_json::json!({ "command": cmd }).to_string();
        let green = FailedTestRuns::default();

        let m = verification_nudge_message(
            VerificationLevel::Runtime,
            &green,
            Some("go test ./..."),
            false,
            0,
        );
        assert!(
            m.contains("`go test ./...`") && m.contains("does not replace"),
            "{m}"
        );
        assert!(m.contains("do not weaken tests"));

        let mut red = FailedTestRuns::default();
        red.observe(&call("go test ./pkg/discovery"), false, &mods);
        let m0 = verification_nudge_message(VerificationLevel::Compile, &red, None, true, 0);
        assert!(m0.contains("go test ./pkg/discovery") && m0.contains("Do NOT weaken"));
        assert!(m0.contains("relaxed an assertion"));
        assert!(!m0.contains("repeat reminder"));
        let m1 = verification_nudge_message(VerificationLevel::Compile, &red, None, false, 1);
        assert!(m1.contains("repeat reminder") && !m1.contains("relaxed an assertion"));

        let plain = verification_nudge_message(VerificationLevel::None, &green, None, false, 0);
        assert!(plain.contains("Run a real test or smoke check"));
    }

    #[test]
    fn nearest_manifest_wins_over_a_parent_manifest() {
        let outer = scratch("nest");
        std::fs::write(outer.join("Cargo.toml"), "[package]\nname=\"o\"\n").unwrap();
        let inner = outer.join("svc");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("go.mod"), "module x\n").unwrap();
        std::fs::write(inner.join("a.go"), "package a\n").unwrap();
        std::fs::write(inner.join("a_test.go"), "package a\n").unwrap();
        let edited = vec![inner.join("a.go").to_string_lossy().to_string()];
        let cmd = suggested_test_suite_command(&outer, &edited).unwrap();
        assert!(cmd.ends_with("&& go test ./..."), "{cmd}");
        assert!(cmd.contains("svc"), "{cmd}");
        let _ = std::fs::remove_dir_all(outer);
    }
}
