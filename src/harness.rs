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
pub mod path_guard;
pub mod removal_guard;
pub mod selective_commit;
pub mod tamper;
pub mod version_guard;
pub mod worktree;

/// Local-model context guard: max read-only file reads executed per agent turn. Beyond this
/// budget the turn stops dispatching reads and asks the model to analyze what it already
/// gathered, avoiding local KV-cache prefill stalls on huge parallel reads.
pub const LOCAL_READ_BUDGET: usize = 8;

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

/// Reserve applied when computing OMP-style compaction budgets (`max(15% of window, 16,384)`,
/// falling back to proportional 15% when the default reserve doesn't leave usable headroom).
pub const DEFAULT_RESERVE_TOKENS: usize = 16_384;
/// OMP-style ceiling on default compaction triggers (`DEFAULT_THRESHOLD_CEILING_TOKENS`):
/// 1M-class windows compact at 690K rather than waiting for 850K+ so full-prefix cache reads
/// don't grow unboundedly.
pub const DEFAULT_THRESHOLD_CEILING_TOKENS: usize = 690_000;
/// Midpoint prune/shake ceiling (50% of `DEFAULT_THRESHOLD_CEILING_TOKENS`).
pub const COMPACT_MIDPOINT_CEILING_TOKENS: usize = DEFAULT_THRESHOLD_CEILING_TOKENS / 2;

/// Token threshold at which turn-start Context Shaking runs.
/// Scales proportionally at 50% of the model's declared `max_ctx_tokens` for both local and
/// cloud models, capped at `COMPACT_MIDPOINT_CEILING_TOKENS` (345k, half of OMP's 690k ceiling)
/// with a minimum floor for tiny windows and a 32k TPM guard for free-tier endpoints.
pub fn turn_start_shake_threshold(_is_local: bool, is_free: bool, max_ctx_tokens: usize) -> usize {
    let base = if max_ctx_tokens == 0 {
        FIRST_TURN_SHAKE_TOKENS
    } else {
        (max_ctx_tokens / 2).clamp(LOCAL_SHAKE_MIN_TOKENS, COMPACT_MIDPOINT_CEILING_TOKENS)
    };
    if is_free {
        base.min(FREE_TURN_SHAKE_TOKENS)
    } else {
        base
    }
}
/// Prune budget for the "compact old tool messages" gate inside `compact_messages_for_model`.
/// Scales proportionally at 50% of the model's declared context window for both local and cloud
/// models, capped at `COMPACT_MIDPOINT_CEILING_TOKENS` (345k, half of OMP's 690k ceiling).
pub const COMPACT_PRUNE_BUDGET_FALLBACK: usize = 16_000;
pub const COMPACT_PRUNE_BUDGET_MIN: usize = 8_000;

/// Compute that prune budget (50% midpoint of `max_ctx_tokens`, capped at 345k). Unknown context
/// (0) falls back to a fixed small budget.
pub fn compact_prune_budget(max_ctx_tokens: usize) -> usize {
    if max_ctx_tokens == 0 {
        COMPACT_PRUNE_BUDGET_FALLBACK
    } else {
        (max_ctx_tokens / 2).clamp(COMPACT_PRUNE_BUDGET_MIN, COMPACT_MIDPOINT_CEILING_TOKENS)
    }
}

/// Minimum message count required at turn start before full compaction summarizes a session.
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
/// Free-tier endpoints stay capped at `FREE_TOKEN_CAP` to respect TPM limits; all other models
/// (local or cloud) scale directly with their declared `max_ctx_tokens`.
pub fn tier_token_cap(is_free: bool, max_ctx_tokens: usize) -> usize {
    if is_free {
        FREE_TOKEN_CAP
    } else if max_ctx_tokens == 0 {
        STANDARD_TOKEN_CAP
    } else {
        max_ctx_tokens
    }
}

/// Hard-compaction threshold in tokens following OMP's `resolveThresholdTokens` formula:
/// `min(window - effective_reserve, 690_000)` where `effective_reserve` is
/// `max(floor(window * 15%), 16_384)` clamped to at most `25%` of the window so small
/// 16k–32k windows stay strictly monotonic and above the 50% prune/shake midpoint,
/// further bounded by `token_cap` (for free-tier).
pub fn hard_compact_threshold(max_ctx_tokens: usize, token_cap: usize) -> usize {
    if max_ctx_tokens == 0 {
        return token_cap;
    }
    let proportional_reserve = ((max_ctx_tokens * 15) / 100).max(1);
    let max_reserve = (max_ctx_tokens / 4).max(1);
    let effective_reserve = proportional_reserve
        .max(DEFAULT_RESERVE_TOKENS)
        .min(max_reserve);
    let budget = max_ctx_tokens
        .saturating_sub(effective_reserve)
        .min(max_ctx_tokens.saturating_sub(1))
        .min(DEFAULT_THRESHOLD_CEILING_TOKENS);
    budget.min(token_cap)
}

/// Whether a full compaction should run at the current turn position (OMP-style: purely
/// token-budget driven, never triggered by message count alone). At turn start we still
/// require `message_count > MESSAGE_COUNT_HARD_LIMIT` so tiny sessions aren't summarized;
/// mid-turn even a small message list compacts immediately if a single huge tool result
/// overflows the token threshold.
pub fn should_full_compact(
    total_turn_steps: usize,
    effective_tok: usize,
    message_count: usize,
    compact_threshold: usize,
) -> bool {
    if total_turn_steps == 0 {
        effective_tok >= compact_threshold && message_count > MESSAGE_COUNT_HARD_LIMIT
    } else {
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
pub(crate) fn split_compound_command(cmd: &str) -> Vec<&str> {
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
/// `go test -race -count=1 -v ./...` → `["go", "test", "./..."]`), each paired with its
/// command text (wrappers stripped, quoting kept) so it can be re-run verbatim.
fn test_invocation_parts(cmd: &str, modified_files: &[String]) -> Vec<(Vec<String>, String)> {
    split_compound_command(cmd)
        .into_iter()
        .filter(|part| classify_single_subcommand(part, modified_files) == VerificationLevel::Test)
        .filter_map(|part| {
            let cleaned = strip_env_vars_and_wrappers(part);
            let tokens = normalize_test_tokens(cleaned);
            (!tokens.is_empty()).then(|| (tokens, cleaned.to_string()))
        })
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
    test_output_verdict(tool_output) == Some(true)
}

/// Flags that make a test runner list, collect or only build tests instead of running them,
/// or run only an incidental subset (`go test -list`, `pytest --collect-only`/`--lf`,
/// `cargo test --no-run`/`--ignored`, `jest --listTests`/`--onlyChanged`). Such a command can
/// exit 0 without executing the suite.
///
/// Judged on the command text: normalization drops these flags as non-narrowing.
fn test_command_does_not_run(cleaned: &str) -> bool {
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    let first = tokens
        .first()
        .map(|t| t.rsplit('/').next().unwrap_or(t))
        .unwrap_or("");
    let has = |f: &str| {
        tokens
            .iter()
            .any(|t| *t == f || t.strip_prefix(f).is_some_and(|r| r.starts_with('=')))
    };
    match first {
        "go" => has("-list") || has("-c"),
        "cargo" => has("--no-run") || has("--list"),
        _ => [
            "--collect-only",
            "--co",
            "--setup-plan",
            "--fixtures",
            "--lf",
            "--last-failed",
            "--sw",
            "--stepwise",
            "--listTests",
            "--list-tests",
            "--list",
            "--onlyChanged",
            "--changedSince",
            "--if-present",
            "--version",
            "--help",
        ]
        .iter()
        .any(|f| has(f)),
    }
}

/// True when the output says the runner executed no test at all (`[no tests to run]`,
/// `no tests ran`, `No tests found`, `collected 0 items`, or every cargo `test result:` line at
/// 0 passed / 0 failed). A zero exit then proves nothing.
fn output_ran_no_tests(output: &str) -> bool {
    let lower = crate::tools::strip_ansi_codes_for_diag(output).to_ascii_lowercase();
    let says_none = [
        "no tests ran",
        "no tests found",
        "[no tests to run]",
        "collected 0 items",
        "ran 0 tests",
        "0 passing",
        "tests: 0 total",
        "no test files found",
        "# tests 0",
    ]
    .iter()
    .any(|p| lower.contains(p));
    if says_none {
        // A package that did run tests next to one that matched none is still a run.
        let ran_some = lower.lines().any(|l| {
            let l = l.trim();
            ((l.starts_with("ok  \t") || l.starts_with("ok \t"))
                && !l.contains("[no tests to run]"))
                || l.split(|c: char| c.is_whitespace() || c == ',')
                    .collect::<Vec<_>>()
                    .windows(2)
                    .any(|w| w[0].parse::<u64>().is_ok_and(|n| n > 0) && w[1].starts_with("pass"))
        });
        return !ran_some;
    }
    let mut results = lower
        .lines()
        .filter(|l| l.contains("test result:"))
        .peekable();
    results.peek().is_some() && results.all(|l| l.contains(" 0 passed") && l.contains(" 0 failed"))
}

/// Pass/fail as reported by a test runner's own summary lines, independent of the exit status
/// (which a pipe such as `| tail -5` masks). `None` when no known summary is visible.
///
/// Count-based failures (`1 failed`) only count on summary-shaped lines, so a log line like
/// `retry 2 failed` inside a passing run never turns it red.
fn test_output_verdict(output: &str) -> Option<bool> {
    let clean = crate::tools::strip_ansi_codes_for_diag(output);
    let mut passed = false;
    for raw in clean.lines() {
        let line = raw.trim();
        if line.contains("test result: FAILED")
            || line.starts_with("--- FAIL:")
            || line.starts_with("FAIL\t")
            || line.starts_with("FAIL ")
            || line == "FAIL"
            || line.starts_with("FAILED ")
            || line.starts_with("FAILURES!")
            || line.starts_with("ERRORS!")
            || line.starts_with("Failed!")
            || line.starts_with("BUILD FAILED")
            || line.ends_with("BUILD FAILURE")
            || line == "Some tests failed."
            || line.ends_with(":test FAILED")
        {
            return Some(false);
        }
        if line.contains("test result: ok.")
            || line.starts_with("ok  \t")
            || line.starts_with("ok \t")
            || line == "PASS"
            || line.starts_with("PASS ")
            || line.starts_with("Passed!")
            || line.starts_with("OK (")
            || line == "OK"
            || line.starts_with("BUILD SUCCESSFUL")
            || line.ends_with("BUILD SUCCESS")
            || line.contains("All tests passed!")
        {
            passed = true;
        }
        let lower = line.to_ascii_lowercase();
        // Node TAP (`node --test`): `# fail 1` / `# pass 9`.
        if let Some(n) = lower
            .strip_prefix("# fail ")
            .and_then(|r| r.trim().parse::<u64>().ok())
        {
            if n > 0 {
                return Some(false);
            }
        }
        if let Some(n) = lower
            .strip_prefix("# pass ")
            .and_then(|r| r.trim().parse::<u64>().ok())
        {
            passed |= n > 0;
        }
        // JUnit-style (Maven surefire): `Tests run: 10, Failures: 1, Errors: 0, Skipped: 0`.
        if lower.contains("tests run:") && lower.contains("failures:") {
            let after = |key: &str| -> u64 {
                lower
                    .split(key)
                    .nth(1)
                    .and_then(|r| {
                        r.trim_start()
                            .split(|c: char| !c.is_ascii_digit())
                            .next()
                            .and_then(|d| d.parse().ok())
                    })
                    .unwrap_or(0)
            };
            if after("failures:") > 0 || after("errors:") > 0 {
                return Some(false);
            }
            passed = true;
            continue;
        }
        let toks: Vec<&str> = lower
            .split(|c: char| c.is_whitespace() || ",;|()[]".contains(c))
            .filter(|t| !t.is_empty())
            .collect();
        let word = |t: &str| t.trim_end_matches(['.', ':', '!']).to_string();
        // A summary line: pytest's `=== ... ===` banner, a bare `1 failing` (mocha), a
        // `Tests:` header (jest/vitest), or a second count beside the failure count
        // (`10 examples, 1 failure`, `10 tests, 1 failure`, `5 runs, ... 1 failures`).
        let summary_like = lower.starts_with('=')
            || toks.len() <= 2
            || lower.starts_with("tests")
            || toks.windows(2).any(|w| {
                w[0].parse::<u64>().is_ok()
                    && matches!(
                        word(w[1]).as_str(),
                        "passed"
                            | "passing"
                            | "total"
                            | "test"
                            | "tests"
                            | "example"
                            | "examples"
                            | "runs"
                            | "assertions"
                            | "skipped"
                            | "pending"
                    )
            });
        for w in toks.windows(2) {
            let Ok(n) = w[0].parse::<u64>() else { continue };
            match word(w[1]).as_str() {
                "failed" | "failing" | "failures" | "failure" | "fail" if summary_like => {
                    if n > 0 {
                        return Some(false);
                    }
                    passed = true;
                }
                "error" | "errors" if lower.starts_with('=') && n > 0 => return Some(false),
                "passed" | "passing" | "pass" if n > 0 => passed = true,
                _ => {}
            }
        }
    }
    passed.then_some(true)
}

/// `cargo test --lib`/`--bins`/`--doc`/`--examples`/`--benches` run one kind of target and
/// skip the rest (integration tests in `tests/`, doc tests); `-- --ignored` runs only the
/// ignored tests.
fn selects_partial_targets(cleaned: &str) -> bool {
    let mut toks = cleaned.split_whitespace();
    let first = toks.next().map(|t| t.rsplit('/').next().unwrap_or(t));
    first == Some("cargo")
        && toks.any(|t| {
            matches!(
                t,
                "--lib" | "--bins" | "--doc" | "--examples" | "--benches" | "--ignored"
            )
        })
}

/// Environment assignments in front of a test command that narrow what it runs
/// (`GOFLAGS=-run=X go test`, `PYTEST_ADDOPTS="-k x" pytest`, `CARGO_TEST_FILTER`...).
fn env_narrows_test_run(part: &str) -> bool {
    let mut rest = part.trim();
    if let Some(r) = rest.strip_prefix("env ") {
        rest = r.trim_start();
    }
    while let Some((word, after)) = rest.split_once(char::is_whitespace) {
        let Some((key, val)) = word.split_once('=') else {
            break;
        };
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            break;
        }
        let val = val.trim_matches(['"', '\'']);
        let has_flag = |flags: &[&str]| {
            val.split_whitespace().any(|t| {
                flags
                    .iter()
                    .any(|f| t == *f || t.strip_prefix(f).is_some_and(|r| r.starts_with('=')))
            })
        };
        let narrows = match key {
            "GOFLAGS" => has_flag(&["-run", "-skip", "-short", "-list"]),
            "PYTEST_ADDOPTS" => has_flag(&["-k", "-m", "--deselect", "--ignore", "--lf"]),
            "JEST_TEST_NAME_PATTERN" | "TEST_FILTER" | "TESTS" | "TEST" | "TESTOPTS" => true,
            _ => false,
        };
        if narrows {
            return true;
        }
        rest = after.trim_start();
    }
    false
}

/// A filter stage after the test command that drops lines (`grep -v`, `sed /FAIL/d`,
/// `awk '!/FAIL/'`) can delete the very summary that says the run failed.
fn pipe_filter_hides_failures(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("grep -v")
        || lower.contains("grep --invert")
        || lower.contains("rg -v")
        || lower.contains("rg --invert")
        || lower.contains("/d'")
        || lower.contains("/d\"")
        || lower.contains("awk '!")
        || lower.contains("awk \"!")
}

/// Whether `part` (a slice of `cmd` returned by [`split_compound_command`]) feeds a single `|`,
/// so the shell's exit status belongs to the downstream filter, not to `part`.
fn pipes_onward(cmd: &str, part: &str) -> bool {
    let end = part.as_ptr() as usize - cmd.as_ptr() as usize + part.len();
    let bytes = cmd.as_bytes();
    bytes.get(end) == Some(&b'|') && bytes.get(end + 1) != Some(&b'|')
}

/// Directory a shell call's test command runs in: the session cwd before the call, then the
/// call's `cwd` argument, then the leading `cd` subcommands (`cd api && go test ./...`).
fn test_run_dir(
    base: &std::path::Path,
    parsed: Option<&serde_json::Value>,
    cmd: &str,
) -> std::path::PathBuf {
    let resolve = |from: &std::path::Path, target: &str| -> Option<std::path::PathBuf> {
        let t = target.trim().trim_matches(|c| c == '"' || c == '\'');
        if t.is_empty() || t == "-" {
            return None;
        }
        let p = crate::tools::expand_tilde(t);
        let abs = if p.is_absolute() { p } else { from.join(p) };
        abs.is_dir().then_some(abs)
    };
    let mut dir = base.to_path_buf();
    if let Some(c) = parsed.and_then(|v| v.get("cwd")).and_then(|v| v.as_str()) {
        if let Some(d) = resolve(&dir, c) {
            dir = d;
        }
    }
    for part in split_compound_command(cmd) {
        let Some(target) = part.trim().strip_prefix("cd ") else {
            break;
        };
        if let Some(d) = resolve(&dir, target) {
            dir = d;
        }
    }
    dir
}

/// The project's declared test command that `cmd` runs, if any. A one-line declaration must
/// start one of the subcommands (so `echo "zig build test"` never counts); a compound
/// declaration (`cd tests && ./run.sh`) must appear verbatim.
fn runs_declared_command(cmd: &str, declared: &str) -> bool {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let decl = norm(declared);
    if decl.is_empty() {
        return false;
    }
    if split_compound_command(declared).len() > 1 {
        return norm(cmd).contains(&decl);
    }
    split_compound_command(cmd).into_iter().any(|part| {
        let p = norm(strip_env_vars_and_wrappers(part));
        p == decl || p.starts_with(&format!("{decl} "))
    })
}

/// Job id announced by a shell call that went to the background (explicitly or after the
/// auto-background threshold), so its outcome is not known yet.
fn background_job_id(output: &str) -> Option<&str> {
    let (marker, rest) = if let Some(i) = output.find("promoted to background job `") {
        ("promoted to background job `", &output[i..])
    } else if output.starts_with("Background job `") && output.contains("` started (PID") {
        ("Background job `", output)
    } else {
        return None;
    };
    rest[marker.len()..].split('`').next()
}

/// `(job id, exit code)` from a `bash` `wait`/`status` report of a finished background job.
fn finished_job_report(output: &str) -> Option<(&str, i32)> {
    let rest = output.strip_prefix("Job `")?;
    let (id, rest) = rest.split_once('`')?;
    let head = rest.lines().next()?;
    let code = head
        .split("status: exited (")
        .nth(1)?
        .split(')')
        .next()?
        .trim()
        .parse()
        .ok()?;
    Some((id, code))
}

/// Names of the failing tests in a runner's output: pytest `FAILED path::name`, go
/// `--- FAIL: Name`, cargo `test a::b ... FAILED`, unittest `FAIL: name (mod.Class)`, jest
/// `● suite › name`, TAP `not ok N - name`. Sorted and deduplicated; empty when the output has
/// no parsable names.
pub fn failing_test_names(output: &str) -> Vec<String> {
    let clean = crate::tools::strip_ansi_codes_for_diag(output);
    let mut names: Vec<String> = Vec::new();
    for raw in clean.lines() {
        let line = raw.trim();
        let name: Option<&str> = if let Some(rest) = line.strip_prefix("FAILED ") {
            rest.split_whitespace().next()
        } else if let Some(rest) = line.strip_prefix("--- FAIL: ") {
            rest.split_whitespace().next()
        } else if let Some(rest) = line
            .strip_prefix("FAIL: ")
            .or_else(|| line.strip_prefix("ERROR: "))
        {
            Some(rest.trim())
        } else if let Some(rest) = line
            .strip_prefix("test ")
            .and_then(|r| r.strip_suffix(" ... FAILED"))
        {
            Some(rest.trim())
        } else if let Some(rest) = line.strip_prefix("● ") {
            Some(rest.trim()).filter(|r| !r.starts_with("Console"))
        } else {
            line.strip_prefix("not ok ").map(|rest| {
                rest.trim_start_matches(|c: char| c.is_ascii_digit())
                    .trim_start_matches(" - ")
                    .trim()
            })
        };
        if let Some(n) = name.filter(|n| !n.is_empty() && !n.starts_with('(')) {
            names.push(n.to_string());
        }
    }
    names.sort();
    names.dedup();
    names
}

/// What a baseline run of a test command (on the pre-edit tree) says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaselineOutcome {
    /// The suite was green before the edits.
    Green,
    /// The suite was already red; these tests failed.
    Red(Vec<String>),
    /// No test summary: the runner never ran, timed out, or the tree could not be rebuilt.
    Unknown,
}

pub fn baseline_outcome(output: &str) -> BaselineOutcome {
    match test_output_verdict(output) {
        Some(true) => BaselineOutcome::Green,
        Some(false) => BaselineOutcome::Red(failure_signatures(output)),
        None => BaselineOutcome::Unknown,
    }
}

/// Failing test names, each followed by the message lines printed under it: the same test
/// failing for a different reason (`=9 want 10` before, `=8 want 10` after) is a different
/// failure, so an edit that changes how an already-red test fails is never excused as "it was
/// red before". Durations (`(0.00s)`, `0.123s`) are dropped from the lines first: they differ
/// between any two runs.
pub fn failure_signatures(output: &str) -> Vec<String> {
    let clean = crate::tools::strip_ansi_codes_for_diag(output);
    let names = failing_test_names(output);
    let mut sigs: Vec<String> = Vec::new();
    for name in &names {
        let mut detail: Vec<String> = Vec::new();
        let mut in_block = false;
        for raw in clean.lines() {
            let line = raw.trim();
            // A whole-token match: `TestA` must not open the block of `TestAB`.
            let names_this = line
                .split(|c: char| !(c.is_alphanumeric() || "_:.$/#-".contains(c)))
                .any(|tok| tok == name);
            if names_this
                && (line.starts_with("--- FAIL")
                    || line.starts_with("FAILED")
                    || line.starts_with("FAIL:")
                    || line.starts_with("ERROR:")
                    || line.starts_with("●")
                    || line.starts_with("not ok")
                    || line.starts_with("test ")
                    || line.starts_with("---- "))
            {
                in_block = true;
                continue;
            }
            // Runners print the reason indented under the failure header (go, jest, mocha,
            // TAP); the next unindented line is another header or the summary.
            if in_block {
                if line.is_empty() || !raw.starts_with([' ', '\t']) || detail.len() >= 12 {
                    in_block = false;
                    continue;
                }
                detail.push(strip_durations(line));
            }
        }
        sigs.push(if detail.is_empty() {
            name.clone()
        } else {
            format!("{name}\n{}", detail.join("\n"))
        });
    }
    sigs
}

/// `line` reduced to what describes the failure: without duration tokens (`(0.00s)`, `0.123s`,
/// `12ms`), source positions (`calc.go:42:5` -> `calc.go`), hex addresses and offsets
/// (`0xc000012345`, `+0x1d`). Any unrelated edit shifts those between two runs.
fn strip_durations(line: &str) -> String {
    line.split_whitespace()
        .filter_map(|tok| {
            let t = tok.trim_matches(|c: char| "()[],".contains(c));
            let num = t.trim_end_matches("ms").trim_end_matches('s');
            if num != t && !num.is_empty() && num.chars().all(|c| c.is_ascii_digit() || c == '.') {
                return None;
            }
            let hex = t.trim_start_matches('+');
            if hex.starts_with("0x") && hex[2..].chars().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            // `file:12:5:` / `file:12` -> `file`.
            let mut parts = tok.split(':');
            let head = parts.next().unwrap_or(tok);
            let positional = parts
                .clone()
                .all(|p| p.is_empty() || p.chars().all(|c| c.is_ascii_digit()));
            if parts.clone().next().is_some() && positional && !head.is_empty() {
                return Some(head.to_string());
            }
            Some(tok.to_string())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A failed run caused by the environment, not by the code: the runner is missing or has no
/// such target. Needs the absence of any test summary, so a passing suite that merely prints
/// "command not found" is never mistaken for one.
fn is_env_error(output: &str) -> bool {
    test_output_verdict(output).is_none()
        && [
            "No module named pytest",
            "No module named 'pytest'",
            "command not found",
            "No rule to make target",
            "is not recognized as an internal",
        ]
        .iter()
        .any(|p| output.contains(p))
}

/// A `bash` result that means the command never ran: refused by the approval gate, the
/// protected-path policy or the sandbox, or not spawned at all. Such a call proves nothing,
/// green or red, and a zero exit code must not be read into it.
pub fn command_never_ran(output: &str) -> bool {
    let head = output.trim_start();
    [
        "User rejected command in SAFE mode.",
        "User declined sensitive command in AUTO mode.",
        "User declined sensitive script execution in AUTO mode.",
        "BLOCKED by ",
        "BLOCKED: ",
        "Sandbox error:",
        "Failed to spawn:",
        "Execution error:",
        "Background spawn error:",
        "[SPAVN Bash Interceptor]:",
        "[SPAVN] READ-ONLY PHASE",
    ]
    .iter()
    .any(|p| head.starts_with(p))
}

/// True when the user's prompt restricts which commands may run ("do not run", "only run X",
/// "çalıştırma", "yalnızca ..."). SPAVN then never runs the suite on its own.
pub fn user_forbids_running(prompt: &str) -> bool {
    let p = prompt.to_lowercase();
    [
        "don't run",
        "do not run",
        "dont run",
        "never run",
        "without running",
        "no need to run",
        "only run",
        "just run",
        "çalıştırma",
        "calistirma",
        "koşturma",
        "kosturma",
        "sadece",
        "yalnızca",
        "yalnizca",
    ]
    .iter()
    .any(|k| p.contains(k))
}

/// Runs `job` in a pre-edit copy of its project and reports what the suite said. Everything
/// that can go wrong (no git, a dirty tree, a timeout) is [`BaselineOutcome::Unknown`]: a
/// baseline is evidence or nothing.
pub fn run_baseline(
    job: &BaselineJob,
    snaps: &[(String, Option<String>)],
    timeout: std::time::Duration,
) -> BaselineOutcome {
    use std::process::{Command, Stdio};
    let Ok((tree, dir)) = prepare_baseline_tree(&job.dir, snaps) else {
        return BaselineOutcome::Unknown;
    };
    let log = tree.with_extension("log");
    let outcome = (|| -> Option<BaselineOutcome> {
        let out = std::fs::File::create(&log).ok()?;
        let err = out.try_clone().ok()?;
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(&job.cmd)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .env("SPAVN_UPDATE_CHECK", "0");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().ok()?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match child.try_wait().ok()? {
                Some(_) => break,
                None if std::time::Instant::now() >= deadline => {
                    #[cfg(unix)]
                    {
                        let _ = Command::new("kill")
                            .arg("-KILL")
                            .arg(format!("-{}", child.id()))
                            .status();
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                None => std::thread::sleep(std::time::Duration::from_millis(100)),
            }
        }
        Some(baseline_outcome(
            &std::fs::read_to_string(&log).unwrap_or_default(),
        ))
    })();
    let _ = std::fs::remove_dir_all(&tree);
    let _ = std::fs::remove_file(&log);
    outcome.unwrap_or(BaselineOutcome::Unknown)
}

/// A scratch copy of the project as it was before this turn's edits: `HEAD` of the enclosing
/// git repository with every edited file rolled back to its pre-edit content (`snaps` holds
/// `(path, previous content)` in edit order; the first entry per file is the pre-turn state).
///
/// Exact or nothing: every uncommitted change in the repository must be one of this turn's own
/// edits, otherwise the copy would not be the pre-turn tree and the baseline would lie.
/// Returns `(tree root, project directory inside it)`; the caller removes the tree.
pub fn prepare_baseline_tree(
    dir: &std::path::Path,
    snaps: &[(String, Option<String>)],
) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    fn git(at: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
        let out = Command::new("git")
            .args(["-c", "core.fsmonitor=false", "-C"])
            .arg(at)
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
    let top = git(dir, &["rev-parse", "--show-toplevel"])?;
    let top = canonical(Path::new(String::from_utf8_lossy(&top).trim()));
    let rel_dir = canonical(dir)
        .strip_prefix(&top)
        .map(Path::to_path_buf)
        .map_err(|_| "project is outside the repository".to_string())?;

    let mut pre: Vec<(PathBuf, Option<&str>)> = Vec::new();
    for (target, prev) in snaps {
        let abs = canonical(Path::new(target));
        if !pre.iter().any(|(p, _)| *p == abs) {
            pre.push((abs, prev.as_deref()));
        }
    }
    let status = git(
        &top,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    for entry in status.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let s = String::from_utf8_lossy(entry);
        if s.len() < 4 || s[..2].contains('R') || s[..2].contains('C') {
            return Err("renamed or unparsable change in the repository".to_string());
        }
        let abs = canonical(&top.join(&s[3..]));
        if !pre.iter().any(|(p, _)| *p == abs) {
            return Err(format!("uncommitted change outside this turn: {}", &s[3..]));
        }
    }
    let files = git(&top, &["ls-files", "-z"])?;
    if files.split(|b| *b == 0).count() > 20_000 {
        return Err("repository too large to copy".to_string());
    }

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tree = std::env::temp_dir().join(format!("spavn-baseline-{}-{stamp}", std::process::id()));
    let tarball = tree.with_extension("tar");
    let built = (|| -> Result<(), String> {
        std::fs::create_dir_all(&tree).map_err(|e| e.to_string())?;
        git(
            &top,
            &[
                "archive",
                "--format=tar",
                "-o",
                &tarball.to_string_lossy(),
                "HEAD",
            ],
        )?;
        let st = Command::new("tar")
            .arg("-xf")
            .arg(&tarball)
            .arg("-C")
            .arg(&tree)
            .status()
            .map_err(|e| e.to_string())?;
        if !st.success() {
            return Err("could not unpack the HEAD snapshot".to_string());
        }
        for (abs, prev) in &pre {
            let Ok(rel) = abs.strip_prefix(&top) else {
                return Err("edited file outside the repository".to_string());
            };
            let at = tree.join(rel);
            match prev {
                Some(content) => {
                    if let Some(parent) = at.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    std::fs::write(&at, content).map_err(|e| e.to_string())?;
                }
                None => {
                    let _ = std::fs::remove_file(&at);
                }
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&tarball);
    match built {
        Ok(()) => Ok((tree.clone(), tree.join(rel_dir))),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tree);
            Err(e)
        }
    }
}

/// Gate activity counters, printed with `-j` so a harness change can be measured by `spavn-eval`.
#[derive(Debug, Clone, Copy)]
pub enum GateStat {
    Nudge,
    AutoRun,
    UnprovenFooter,
    Baseline,
    ModelTestRun,
}

static GATE_COUNTS: [std::sync::atomic::AtomicUsize; 5] = [
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
];
static GATE_FINAL_GREEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static GATE_TAMPERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Records that this process ended a turn with tests still weakened.
pub fn gate_set_tampered(tampered: bool) {
    GATE_TAMPERED.store(tampered, std::sync::atomic::Ordering::Relaxed);
}

pub fn gate_tampered() -> bool {
    GATE_TAMPERED.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn gate_stat_add(stat: GateStat) {
    GATE_COUNTS[stat as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the gate's last verdict this process was "a test ran green and nothing is red".
pub fn gate_set_final_green(green: bool) {
    GATE_FINAL_GREEN.store(green, std::sync::atomic::Ordering::Relaxed);
}

pub fn gate_stats_json() -> serde_json::Value {
    let n = |s: GateStat| GATE_COUNTS[s as usize].load(std::sync::atomic::Ordering::Relaxed);
    serde_json::json!({
        "nudges": n(GateStat::Nudge),
        "autoruns": n(GateStat::AutoRun),
        "unproven_footers": n(GateStat::UnprovenFooter),
        "baselines": n(GateStat::Baseline),
        "model_test_runs": n(GateStat::ModelTestRun),
        "final_green": GATE_FINAL_GREEN.load(std::sync::atomic::Ordering::Relaxed),
        "tampered": gate_tampered(),
    })
}

/// `false` when the environment variable turns a gate feature off (`0`, `false`, `off`).
pub fn gate_feature_enabled(var: &str) -> bool {
    !matches!(
        std::env::var(var)
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Ok("0") | Ok("false") | Ok("off")
    )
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
            Self::Python => {
                matches!(tok, "--lf" | "--last-failed" | "--sw" | "--stepwise")
                    || ["-k=", "-m=", "--ignore=", "--ignore-glob=", "--deselect="]
                        .iter()
                        .any(|p| tok.starts_with(p))
            }
            Self::JsTs => {
                matches!(
                    tok,
                    "--onlyChanged"
                        | "--onlyFailures"
                        | "--changed"
                        | "--findRelatedTests"
                        | "--related"
                ) || [
                    "--changedSince=",
                    "-t=",
                    "--testNamePattern=",
                    "--test-name-pattern=",
                    "--grep=",
                    "-g=",
                    "--filter=",
                    "--testPathPattern=",
                ]
                .iter()
                .any(|p| tok.starts_with(p))
            }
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

/// True when a normalized test run selects whole directories rather than single tests:
/// unfiltered (`go test ./...`, `pytest`), or only directory targets (`pytest tests/`,
/// `go test ./pkg/...`). A test-name filter (`-run`, `-k`, `-t`, `--filter`; a positional
/// `cargo test name`) or a single test file narrows it. Runs SPAVN cannot parse count as
/// suite-wide: nothing in them is known to narrow.
fn is_suite_wide_run(tokens: &[String], dir: Option<&std::path::Path>) -> bool {
    let Some(eco) = classify_test_ecosystem(tokens) else {
        return true;
    };
    if eco.is_unfiltered_full_suite(tokens) {
        return true;
    }
    let raw: Vec<&str> = tokens.iter().map(String::as_str).collect();
    let targets = &raw[eco.runner_prefix_len(&raw)..];
    if eco == TestEcosystem::Rust {
        // `cargo test -p crate` is that crate's whole suite; a positional name filters it.
        return targets.len() % 2 == 0 && targets.chunks(2).all(|pair| pair[0] == "-p");
    }
    if !targets.is_empty()
        && targets.iter().all(|t| {
            !t.starts_with('-')
                && (*t == "."
                    || *t == "./..."
                    || t.ends_with("/...")
                    || dir.is_some_and(|d| d.join(t).is_dir()))
        })
    {
        return true;
    }
    if eco == TestEcosystem::Python {
        if let Some(d) = dir {
            if targets_cover_all_python_tests(targets, d) {
                return true;
            }
        }
    }
    false
}

/// True when `targets` (ignoring harmless verbosity/output flags, rejecting filter flags and
/// `::` node-id filters) cover every Python test file discovered in `dir` (up to depth 3).
fn targets_cover_all_python_tests(targets: &[&str], dir: &std::path::Path) -> bool {
    let mut file_targets: Vec<&str> = Vec::new();
    for &t in targets {
        if t.contains("::") {
            return false;
        }
        if t.starts_with('-') {
            let harmless = matches!(
                t,
                "-v" | "-vv"
                    | "-vvv"
                    | "-q"
                    | "-s"
                    | "-x"
                    | "-b"
                    | "-f"
                    | "-c"
                    | "--verbose"
                    | "--quiet"
                    | "--no-header"
                    | "--failfast"
                    | "--buffer"
                    | "--catch"
            ) || t.starts_with("--tb=")
                || t.starts_with("-r");
            if !harmless {
                return false;
            }
            continue;
        }
        file_targets.push(t);
    }
    if file_targets.is_empty() {
        return false;
    }
    let mut covered = std::collections::HashSet::new();
    for t in file_targets {
        let candidate = if t.ends_with(".py") {
            dir.join(t)
        } else {
            dir.join(format!("{}.py", t.replace('.', "/")))
        };
        if let Ok(p) = std::fs::canonicalize(candidate) {
            covered.insert(p);
        } else {
            return false;
        }
    }
    let mut discovered: Vec<std::path::PathBuf> = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        if depth > 3 || discovered.len() > 64 {
            return false;
        }
        let Ok(rd) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if path.is_dir() {
                if !matches!(
                    name_s.as_ref(),
                    ".git"
                        | "target"
                        | "node_modules"
                        | ".venv"
                        | "venv"
                        | "__pycache__"
                        | ".pytest_cache"
                ) && !name_s.starts_with('.')
                {
                    stack.push((path, depth + 1));
                }
            } else if is_test_like_path(&path.to_string_lossy()) {
                if let Ok(c) = std::fs::canonicalize(&path) {
                    discovered.push(c);
                }
            }
        }
    }
    !discovered.is_empty() && discovered.iter().all(|f| covered.contains(f))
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
    /// Test commands that finished green after the most recent edit. Smoke/runtime checks
    /// never land here: they prove one path works, not that the rest of the suite still passes.
    green: Vec<GreenRun>,
    /// Test commands that went to the background after the most recent edit; their outcome
    /// arrives later through a `wait`/`status` report or a completion notice.
    pending: Vec<PendingRun>,
    /// Test runs that failed and were not re-run green since (the "open" failures).
    red: Vec<RedRun>,
    /// Commands that could not start here (missing runner), so the gate can say so.
    unavailable: Vec<String>,
    /// Start of the shell call being observed (see [`Self::note_call_start`]).
    call_started: Option<std::time::SystemTime>,
    /// True when a test command was piped into a downstream filter (`| tail`, `| head`, etc.)
    /// without `pipefail` and produced no parseable pass/fail summary line.
    masked_pipe_seen: bool,
}

#[derive(Debug)]
struct RedRun {
    run: Vec<String>,
    dir: Option<std::path::PathBuf>,
    /// The command as the model wrote it (wrappers stripped), for rerunning on a baseline tree.
    cmd: String,
    /// Failing test names parsed from the output; empty when none could be parsed.
    names: Vec<String>,
    /// [`failure_signatures`] of the run: names plus how each failed.
    sigs: Vec<String>,
    baseline: BaselineState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaselineState {
    Unchecked,
    /// The pre-edit tree could not be tested, so nothing excuses the failure.
    Unavailable,
    /// Every failing test also fails on the pre-edit tree.
    PreExisting,
    /// At least one failing test passes on the pre-edit tree.
    Introduced,
}

/// A red run whose failing tests should be checked against the pre-edit tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineJob {
    pub run: Vec<String>,
    pub dir: std::path::PathBuf,
    /// Shell form of the run, executed in the scratch copy.
    pub cmd: String,
}

#[derive(Debug)]
struct GreenRun {
    /// When the run finished. A file changed before that was either under test or written by
    /// the command itself (its own `sed -i`, a lockfile, a report); one changed after it was
    /// not tested.
    finished: std::time::SystemTime,
    /// The run happened on another machine: it covers no local suite.
    remote: bool,
    /// Canonical directory the run happened in; `None` when unknown (then it covers any project).
    dir: Option<std::path::PathBuf>,
    /// Runner kinds of the full-suite runs in it (see [`runner_kind`]). A narrowed run
    /// (`go test -run TestA`, `pytest -k a`, `cargo test foo`) proves only the tests it
    /// selected, so it clears its own failures but leaves this empty: it never stands in for
    /// the whole suite.
    kinds: Vec<String>,
}

#[derive(Debug)]
struct PendingRun {
    /// When the run started; see [`GreenRun`].
    at: std::time::SystemTime,
    /// Covers only part of the suite (see [`FailedTestRuns::record_green`]).
    partial: bool,
    job: String,
    runs: Vec<Vec<String>>,
    texts: Vec<String>,
    remote: bool,
    dir: Option<std::path::PathBuf>,
    /// The test output was piped onward, so a zero exit proves nothing on its own.
    masked: bool,
}

/// A test suite the edited files belong to: run `cmd` inside `dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuiteDemand {
    pub dir: std::path::PathBuf,
    pub cmd: String,
}

/// The ecosystem a test invocation belongs to (`pytest` and `python3 -m pytest` are one kind),
/// else its runner binary (`make`, `zig`, `run-tests.sh`).
fn runner_kind<S: AsRef<str>>(tokens: &[S]) -> String {
    if let Some(eco) = TestEcosystem::from_tokens(tokens) {
        return format!("{eco:?}");
    }
    let first = tokens.first().map(AsRef::as_ref).unwrap_or("");
    first.rsplit('/').next().unwrap_or(first).to_string()
}

fn canonical(dir: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

impl FailedTestRuns {
    /// Feeds one finished shell call and returns the verification level it earns.
    pub fn observe(
        &mut self,
        raw_args: &str,
        succeeded: bool,
        modified_files: &[String],
    ) -> VerificationLevel {
        self.observe_with_output(raw_args, succeeded, "", modified_files, None)
    }

    /// Feeds one finished shell call along with its captured output and returns the
    /// verification level it earns. Inspects `tool_output` so that compound commands like
    /// `cargo test && git push` where `cargo test` passed (`test result: ok.`) and `git push`
    /// failed do not falsely poison `FailedTestRuns`, and so that a runner's own summary
    /// decides when a pipe (`pytest | tail -5`) masks its exit status.
    ///
    /// `cwd` is the session directory before the call; it locates the run (and the project's
    /// `.spavn/test-command`). `None` leaves the run unlocated: it then covers every project.
    pub fn observe_with_output(
        &mut self,
        raw_args: &str,
        succeeded: bool,
        tool_output: &str,
        modified_files: &[String],
        cwd: Option<&std::path::Path>,
    ) -> VerificationLevel {
        self.observe_inner(raw_args, succeeded, tool_output, modified_files, cwd, false)
    }

    /// [`Self::observe_with_output`] for a call that ran on another machine (`host: m2`). A green
    /// result clears failures and earns its level, but covers no local suite: the remote
    /// checkout is not the local project.
    pub fn observe_remote(
        &mut self,
        raw_args: &str,
        succeeded: bool,
        tool_output: &str,
        modified_files: &[String],
    ) -> VerificationLevel {
        self.observe_inner(raw_args, succeeded, tool_output, modified_files, None, true)
    }

    fn observe_inner(
        &mut self,
        raw_args: &str,
        succeeded: bool,
        tool_output: &str,
        modified_files: &[String],
        cwd: Option<&std::path::Path>,
        remote: bool,
    ) -> VerificationLevel {
        if command_never_ran(tool_output) {
            return VerificationLevel::None;
        }
        let started = self
            .call_started
            .take()
            .unwrap_or_else(std::time::SystemTime::now);
        let (cmd, parsed) = shell_command_text(raw_args);
        if cmd.trim().is_empty() {
            if let Some((job, code)) = finished_job_report(tool_output) {
                return self.observe_job_exit(job, code, false, tool_output);
            }
            if let Some(job) = tool_output
                .strip_prefix("Killed background job `")
                .and_then(|r| r.split('`').next())
            {
                self.pending.retain(|p| p.job != job);
                return VerificationLevel::None;
            }
        }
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
        let run_dir = cwd.map(|base| test_run_dir(base, parsed.as_ref(), &cmd));
        let (mut runs, mut texts): (Vec<Vec<String>>, Vec<String>) =
            test_invocation_parts(&cmd, modified_files)
                .into_iter()
                .unzip();
        let mut level = classify_shell_tool_call(raw_args, modified_files);
        let declared = if remote {
            None
        } else {
            declared_test_command_near(run_dir.as_deref())
                .filter(|decl| runs_declared_command(&cmd, decl))
        };
        if let Some(decl) = &declared {
            let tokens = normalize_test_tokens(strip_env_vars_and_wrappers(decl));
            if !tokens.is_empty() && !runs.contains(&tokens) {
                runs.push(tokens);
                texts.push(decl.clone());
            }
            level = level.max(VerificationLevel::Test);
        }
        let is_test = !runs.is_empty() || level == VerificationLevel::Test;
        if !is_test {
            return if succeeded && !self.is_open() {
                level
            } else if succeeded {
                level.min(VerificationLevel::Compile)
            } else {
                VerificationLevel::None
            };
        }
        // Listing, collecting or only building tests (`go test -list`, `pytest --co`,
        // `cargo test --no-run`) runs none of them; an environment variable that narrows the
        // runner (`GOFLAGS=-run=X`, `PYTEST_ADDOPTS=-k x`) narrows it as surely as a flag.
        // A red result still counts as red; only a pass is void.
        let runs_nothing = texts.iter().any(|t| test_command_does_not_run(t));
        if runs_nothing && succeeded && test_output_verdict(tool_output) != Some(false) {
            return VerificationLevel::Compile.min(level);
        }
        // A run that selects only some targets (`cargo test --lib` skips `tests/` and doc
        // tests) still clears failures it covers, but it is not the whole suite.
        let partial = split_compound_command(&cmd)
            .into_iter()
            .any(env_narrows_test_run)
            || texts.iter().any(|t| selects_partial_targets(t));
        // A test piped into a filter (`| tail`, `| grep`) exits with the filter's status: only
        // the runner's own summary can say whether it passed.
        let masked = !cmd.contains("pipefail")
            && split_compound_command(&cmd).into_iter().any(|part| {
                (classify_single_subcommand(part, modified_files) == VerificationLevel::Test
                    || declared
                        .as_deref()
                        .is_some_and(|d| runs_declared_command(part, d)))
                    && pipes_onward(&cmd, part)
            });
        if let Some(job) = background_job_id(tool_output) {
            self.pending.push(PendingRun {
                at: started,
                partial,
                job: job.to_string(),
                runs,
                texts,
                remote,
                dir: run_dir.as_deref().map(canonical),
                masked,
            });
            return VerificationLevel::None;
        }
        // Exit 0 but the runner executed nothing (`[no tests to run]`, `collected 0 items`):
        // not a pass. A filter that drops failure lines (`| grep -v FAIL`) hides the summary
        // it would need, so it cannot pass either.
        if succeeded && output_ran_no_tests(tool_output) {
            return VerificationLevel::None;
        }
        // A filter that drops lines (`| grep -v FAIL`) can delete the very summary that says
        // the run failed; only a visible runner summary can then vouch for it.
        let hides_failures = masked
            && pipe_filter_hides_failures(&cmd)
            && test_output_verdict(tool_output).is_none();
        let passed = if !succeeded {
            compound_test_subcommand_passed(&cmd, tool_output, modified_files)
        } else if hides_failures {
            self.masked_pipe_seen = true;
            return VerificationLevel::None;
        } else {
            // A red summary wins over a zero exit (`pytest || true`, `pytest | tail`).
            match test_output_verdict(tool_output) {
                Some(v) => v,
                // Masked and no summary: neither green nor red is known, so the gate keeps
                // asking for a visible run.
                None if masked => {
                    self.masked_pipe_seen = true;
                    return VerificationLevel::None;
                }
                None => true,
            }
        };
        if !passed {
            // A runner that never started (`No module named pytest`) is not a red test: the
            // code was not judged. The gate keeps asking, and tells the model to run it
            // another way.
            if is_env_error(tool_output) {
                for text in texts {
                    if !self.unavailable.contains(&text) {
                        self.unavailable.push(text);
                    }
                }
                return VerificationLevel::None;
            }
            self.record_red(runs, texts, run_dir.as_deref().map(canonical), tool_output);
            return VerificationLevel::None;
        }
        self.record_green(&runs, run_dir.as_deref(), remote, partial);
        if self.is_open() {
            level.min(VerificationLevel::Compile)
        } else {
            level
        }
    }

    /// Settles a background test run once its job exits (from a `wait`/`status` report or a
    /// completion notice) and returns the verification level it earns. Unknown jobs and jobs
    /// already settled earn nothing; a timeout settles the job without a verdict.
    pub fn observe_job_exit(
        &mut self,
        job_id: &str,
        exit_code: i32,
        timed_out: bool,
        output: &str,
    ) -> VerificationLevel {
        let Some(i) = self.pending.iter().position(|p| p.job == job_id) else {
            return VerificationLevel::None;
        };
        let run = self.pending.remove(i);
        if timed_out {
            return VerificationLevel::None;
        }
        let verdict = if exit_code != 0 {
            Some(false)
        } else if run.masked {
            test_output_verdict(output)
        } else {
            Some(true)
        };
        match verdict {
            None => return VerificationLevel::None,
            Some(false) => {
                self.record_red(run.runs, run.texts, run.dir, output);
                return VerificationLevel::None;
            }
            Some(true) => {}
        }
        self.record_green(&run.runs, run.dir.as_deref(), run.remote, run.partial);
        if self.is_open() {
            VerificationLevel::Compile
        } else {
            VerificationLevel::Test
        }
    }

    fn record_red(
        &mut self,
        runs: Vec<Vec<String>>,
        texts: Vec<String>,
        dir: Option<std::path::PathBuf>,
        output: &str,
    ) {
        let names = failing_test_names(output);
        let sigs = failure_signatures(output);
        for (run, cmd) in runs.into_iter().zip(texts) {
            if self.red.iter().any(|r| r.run == run) {
                continue;
            }
            self.red.push(RedRun {
                run,
                dir: dir.clone(),
                cmd,
                names: names.clone(),
                sigs: sigs.clone(),
                baseline: BaselineState::Unchecked,
            });
        }
    }

    /// `partial` runs (env-filtered, one target kind) clear failures but never stand in for
    /// the suite.
    fn record_green(
        &mut self,
        runs: &[Vec<String>],
        dir: Option<&std::path::Path>,
        remote: bool,
        partial: bool,
    ) {
        self.masked_pipe_seen = false;
        for run in runs {
            self.red
                .retain(|failed| !test_run_clears_failed(run, &failed.run));
        }
        if partial {
            return;
        }
        // Runners the failure tracker does not parse (`make test`, `flutter test`, the
        // declared command) carry no filter it could see, so a passing run counts as the suite.
        let kinds: Vec<String> = runs
            .iter()
            .filter(|r| is_suite_wide_run(r, dir))
            .map(|r| runner_kind(r))
            .collect();
        if !kinds.is_empty() {
            self.green.push(GreenRun {
                finished: std::time::SystemTime::now(),
                remote,
                dir: dir.map(canonical),
                kinds,
            });
        }
    }

    /// A failure counts while it is not known to predate this turn's edits.
    pub fn is_open(&self) -> bool {
        self.red
            .iter()
            .any(|r| r.baseline != BaselineState::PreExisting)
    }

    /// Red runs worth checking against the pre-edit tree: located, with parsable failing test
    /// names, not checked yet.
    pub fn baseline_jobs(&self) -> Vec<BaselineJob> {
        self.red
            .iter()
            .filter(|r| r.baseline == BaselineState::Unchecked && !r.names.is_empty())
            .filter_map(|r| {
                Some(BaselineJob {
                    run: r.run.clone(),
                    dir: r.dir.clone()?,
                    cmd: r.cmd.clone(),
                })
            })
            .collect()
    }

    /// Records what the pre-edit tree said about `run`. When every failing test also fails on
    /// the pre-edit tree the edits are not to blame: the failure stops being open and the run
    /// counts as the suite having run (the level it earns is returned). A test that passed
    /// before marks the failure as introduced; no usable baseline leaves it open.
    pub fn set_baseline(&mut self, run: &[String], outcome: BaselineOutcome) -> VerificationLevel {
        let Some(idx) = self.red.iter().position(|r| r.run == run) else {
            return VerificationLevel::None;
        };
        let red = &mut self.red[idx];
        red.baseline = match &outcome {
            BaselineOutcome::Unknown => BaselineState::Unavailable,
            BaselineOutcome::Green => BaselineState::Introduced,
            BaselineOutcome::Red(before) => {
                if !before.is_empty() && red.sigs.iter().all(|n| before.contains(n)) {
                    BaselineState::PreExisting
                } else {
                    BaselineState::Introduced
                }
            }
        };
        if red.baseline != BaselineState::PreExisting {
            return VerificationLevel::None;
        }
        let dir = red.dir.clone();
        self.green.push(GreenRun {
            finished: std::time::SystemTime::now(),
            remote: false,
            dir,
            kinds: vec![runner_kind(run)],
        });
        if self.is_open() {
            VerificationLevel::Compile
        } else {
            VerificationLevel::Test
        }
    }

    /// Failures that also fail on the pre-edit tree, joined for a message.
    pub fn describe_preexisting(&self) -> String {
        let mut names: Vec<&str> = self
            .red
            .iter()
            .filter(|r| r.baseline == BaselineState::PreExisting)
            .flat_map(|r| r.names.iter().map(String::as_str))
            .collect();
        names.dedup();
        names.join(", ")
    }

    pub fn has_preexisting(&self) -> bool {
        self.red
            .iter()
            .any(|r| r.baseline == BaselineState::PreExisting)
    }

    /// Commands that could not start in this environment (missing runner).
    pub fn describe_unavailable(&self) -> String {
        self.unavailable
            .iter()
            .map(|c| format!("`{c}`"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// An edit invalidates every earlier green run, and every still-running one, as proof for
    /// the new code.
    pub fn note_mutation(&mut self) {
        self.green.clear();
        self.pending.clear();
        self.masked_pipe_seen = false;
    }

    /// True when a piped test run (`| tail`/`| head`/`| grep` without `pipefail`) hid its summary.
    pub fn masked_pipe_seen(&self) -> bool {
        self.masked_pipe_seen
    }

    /// Marks when the next observed shell call started, so a file the scan later finds
    /// changed during that call is not taken as tested by it.
    pub fn note_call_start(&mut self, at: std::time::SystemTime) {
        self.call_started = Some(at);
    }

    /// A file changed at `at` outside the edit tools (found by the worktree scan): a green
    /// run that finished before it no longer proves anything.
    pub fn note_mutation_at(&mut self, at: std::time::SystemTime) {
        self.green.retain(|g| at <= g.finished);
        // A background run still going is judged when it exits; a file changed before it
        // started predates it, one changed while it runs is covered by the next scan's date.
        self.pending.retain(|p| p.at >= at);
    }

    /// True when a test command passed after the last edit of this turn.
    pub fn green_run_seen(&self) -> bool {
        !self.green.is_empty()
    }

    /// True while a test run started after the last edit is still running in the background.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The suites in `demands` no green run since the last edit covers. A run covers a suite
    /// when it ran inside the suite's project, or in a parent directory with the same kind of
    /// runner (a workspace-root `cargo test` covers a member crate; a root `cargo test` never
    /// covers a nested Go module). An unlocated run covers every suite.
    pub fn unsatisfied_suites(&self, demands: &[SuiteDemand]) -> Vec<SuiteDemand> {
        demands
            .iter()
            .filter(|d| {
                let want = canonical(&d.dir);
                let kind = runner_kind(&d.cmd.split_whitespace().collect::<Vec<_>>());
                !self
                    .green
                    .iter()
                    .filter(|g| !g.remote && !g.kinds.is_empty())
                    .any(|g| match &g.dir {
                        None => true,
                        Some(dir) => {
                            dir.starts_with(&want)
                                || (want.starts_with(dir) && g.kinds.contains(&kind))
                        }
                    })
            })
            .cloned()
            .collect()
    }

    /// The still-failing commands, joined for a gate message (`cargo test; pytest`).
    pub fn describe(&self) -> String {
        self.red
            .iter()
            .filter(|r| r.baseline != BaselineState::PreExisting)
            .map(|r| r.run.join(" "))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// The background test jobs still running, for a gate message (`bg_1`, `bg_2`).
    pub fn describe_pending(&self) -> String {
        self.pending
            .iter()
            .map(|p| format!("`{}`", p.job))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The bilingual footer appended to an accepted answer whose verification is below Test.
/// Names any test that failed and was never re-run green.
pub fn verification_footer(level: VerificationLevel, failed: &FailedTestRuns) -> String {
    if failed.is_open() {
        let mut footer = format!(
            "\n\n⚠ Doğrulama: test başarısız, aynı ya da daha geniş komutla tekrar geçmedi / Verification: a test failed and never passed again with the same or a broader command\n⚠ Hâlâ başarısız / Still failing: `{}`",
            failed.describe()
        );
        if failed.has_preexisting() {
            footer.push_str(&format!(
                "\nℹ Bu testler düzenlemelerden önce de başarısızdı / Already failing before the edits: {}",
                failed.describe_preexisting()
            ));
        }
        return footer;
    }
    let (badge_tr, badge_en) = level.display_badge_tr_en();
    let mut footer = format!("\n\n⚠ Doğrulama: {badge_tr} / Verification: {badge_en}");
    if failed.has_preexisting() {
        footer.push_str(&format!(
            "\nℹ Bu testler düzenlemelerden önce de başarısızdı / These tests already failed before the edits: {}",
            failed.describe_preexisting()
        ));
    }
    if !failed.describe_unavailable().is_empty() {
        footer.push_str(&format!(
            "\n⚠ Test koşucusu bu ortamda başlamadı / Test runner could not start here: {}",
            failed.describe_unavailable()
        ));
    }
    if failed.has_pending() {
        footer.push_str(&format!(
            "\n⚠ Test hâlâ arka planda koşuyor / Test run still running in the background: {}",
            failed.describe_pending()
        ));
    }
    footer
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

/// Directories that are never a project: the filesystem root, the home directory and its
/// ancestors, and the shared temp roots. Their stray files (`~/careful_test.py`, an edited
/// `/tmp/x.sh`, `~/.zsh_history` rewritten by another shell) would otherwise make the gate
/// demand, and auto-run, `python3 -m pytest` over the whole disk.
pub fn is_unscoped_dir(dir: &std::path::Path) -> bool {
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let dir = canon(dir);
    if dir.parent().is_none() {
        return true;
    }
    let home = crate::config::home_dir();
    (home.is_absolute() && canon(&home).starts_with(&dir))
        || [std::path::PathBuf::from("/tmp"), std::env::temp_dir()]
            .iter()
            .any(|t| canon(t) == dir)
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

/// The declared test command governing `dir`: `SPAVN_TEST_CMD`, else the nearest
/// `.spavn/test-command` in `dir` or one of its ancestors.
fn declared_test_command_near(dir: Option<&std::path::Path>) -> Option<String> {
    let Some(dir) = dir else {
        return declared_test_command(None);
    };
    dir.ancestors()
        .take(8)
        .find_map(|d| declared_test_command(Some(d)))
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
        claim(python_suite(dir, 4));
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
    // Weak manifest: a plain Python project (no pyproject/setup) still has a suite when it
    // carries test files next to its code.
    if let Some(cmd) = python_suite(dir, 2) {
        return Ok(Some(cmd));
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

fn is_py_test_file(name: &str) -> bool {
    name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
}

/// Whether `python3 -m pytest` can start here. Probed once per process, on first use.
static PYTEST_AVAILABLE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    std::process::Command::new("python3")
        .args(["-c", "import pytest"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
});

/// The Python suite of `dir`, if it has test files: `python3 -m pytest` when pytest is
/// installed here, else the stdlib runner (`unittest`), which needs no dependency and so
/// cannot fail with `No module named pytest`. Plain `unittest` only finds tests in the
/// current directory tree or in importable packages, so a bare `tests/` folder gets an
/// explicit `discover -s tests`.
fn python_suite(dir: &std::path::Path, depth: usize) -> Option<String> {
    if !any_file(dir, depth, &|n, _| is_py_test_file(n)) {
        return None;
    }
    if *PYTEST_AVAILABLE {
        return Some("python3 -m pytest".to_string());
    }
    let tests_only_in_tests_dir = dir.join("tests").is_dir()
        && !dir.join("tests").join("__init__.py").exists()
        && !any_file(dir, 0, &|n, _| is_py_test_file(n));
    Some(if tests_only_in_tests_dir {
        "python3 -m unittest discover -s tests".to_string()
    } else {
        "python3 -m unittest".to_string()
    })
}

fn has_dir_tests(dir: &std::path::Path, names: &[&str]) -> bool {
    names.iter().any(|n| dir.join(n).is_dir())
}

/// Files whose edits never need the test suite (docs, plain text, licences).
pub fn is_non_code_path(path: &str) -> bool {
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
        ".tmp",
        ".bak",
        ".log",
        ".old",
        ".orig",
        ".cache",
        ".swp",
    ]
    .iter()
    .any(|e| p.ends_with(e))
}

/// True when the turn edited at least one file and every edited file is a non-code asset
/// (markdown, plain text, images, lockfiles). Such edits do not need a behavior-test footer.
pub fn all_non_code_edits(modified_files: &[String]) -> bool {
    !modified_files.is_empty() && modified_files.iter().all(|f| is_non_code_path(f))
}

/// Returns modified non-test web UI files (HTML/CSS/JSX/TSX/Vue/Svelte) that benefit from
/// visual inspection in a real browser (`browser(op="screenshot")`).
pub fn ui_visual_files(modified_files: &[String]) -> Vec<String> {
    modified_files
        .iter()
        .filter(|f| !is_test_like_path(f))
        .filter(|f| {
            let p = f.to_ascii_lowercase();
            [
                ".html", ".htm", ".css", ".scss", ".jsx", ".tsx", ".vue", ".svelte",
            ]
            .iter()
            .any(|ext| p.ends_with(ext))
        })
        .cloned()
        .collect()
}

/// One-shot nudge emitted after tests pass when web UI files were created/edited without any
/// browser visual check in the turn.
pub fn ui_visual_nudge_message(ui_files: &[String]) -> String {
    let preview = ui_files
        .iter()
        .take(4)
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "[SPAVN VISUAL VERIFICATION]: You created/modified UI file(s) ({preview}) without inspecting them in a real browser. Open it over `http://127.0.0.1:<port>/...` (using the app's dev server or a quick temporary `python3 -m http.server` for static HTML — `browser` only allows `http://`/`https://`, not `file://`) and call `browser(op=\"screenshot\", url=...)` (and `browser(op=\"console\")` for JS errors) to visually inspect layout, typography, spacing, and interactive controls — fix any visible defects before finishing. If no preview/server is applicable (e.g. a headless library component), briefly note why and conclude."
    )
}

/// The test suites of the project(s) the edited files belong to; empty when no runnable suite
/// is detected (then the gate never demands one).
///
/// For each edited local file the nearest project directory wins (the walk stops at the first
/// directory that has any build manifest), so a stray parent manifest never hijacks a nested
/// project. Remote (`host:path`) edits and docs-only edits are never second-guessed.
pub fn suite_demands(root: &std::path::Path, modified_files: &[String]) -> Vec<SuiteDemand> {
    use crate::tools::{expand_tilde, split_remote_prefix};
    let local: Vec<&String> = modified_files
        .iter()
        .filter(|f| split_remote_prefix(f).is_none())
        .collect();
    if local.is_empty() || local.iter().all(|f| is_non_code_path(f)) {
        return Vec::new();
    }
    if let Some(cmd) = declared_test_command(None) {
        return vec![SuiteDemand {
            dir: root.to_path_buf(),
            cmd,
        }];
    }
    let mut demands: Vec<SuiteDemand> = Vec::new();
    let mut seen: Vec<std::path::PathBuf> = Vec::new();
    for raw in local.iter().filter(|f| !is_non_code_path(f)) {
        let p = expand_tilde(raw);
        let abs = if p.is_absolute() { p } else { root.join(p) };
        let mut cur = abs.parent().map(std::path::Path::to_path_buf);
        let within_root = abs.starts_with(root);
        for _ in 0..8 {
            let Some(dir) = cur else { break };
            if seen.contains(&dir) || is_unscoped_dir(&dir) {
                break;
            }
            match suite_for_dir(&dir) {
                Ok(found) => {
                    seen.push(dir.clone());
                    if let Some(cmd) = found {
                        demands.push(SuiteDemand { dir, cmd });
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
    demands
}

/// The command line(s) naming `demands` for the model: `cd <dir> && <cmd>` outside `root`, at
/// most three, joined with `; `. `None` when nothing is demanded.
pub fn format_suite_demands(root: &std::path::Path, demands: &[SuiteDemand]) -> Option<String> {
    let mut cmds: Vec<String> = Vec::new();
    for d in demands {
        let full = if d.dir == root {
            d.cmd.clone()
        } else {
            format!("cd {} && {}", d.dir.display(), d.cmd)
        };
        if !cmds.contains(&full) {
            cmds.push(full);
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
        if failed.has_preexisting() {
            m.push_str(&format!(
                " These tests already failed before your edits and are not yours to fix here: {}.",
                failed.describe_preexisting()
            ));
        }
        if edited_tests {
            m.push_str(" You edited test files this turn: confirm none of those edits relaxed an assertion.");
        }
        if failed.masked_pipe_seen() {
            m.push_str(" Note: a previous test run piped output through `| tail`/`| head`/`| grep` without `pipefail` and hid its pass/fail summary line; re-run directly WITHOUT piping so the summary line is visible.");
        }
        if round > 0 {
            m.push_str(" This is a repeat reminder; the final answer will carry a visible warning while any test stays red.");
        }
        m.push(' ');
        m.push_str(TAIL);
        return m;
    }
    if failed.has_pending() {
        return format!(
            "[SPAVN VERIFICATION GATE]: The test run you started is still running in the background ({}). Its result is not known yet. Wait for it with `bash({{\"op\":\"wait\",\"job_id\":\"<id>\"}})` and report the exact result before finishing. {}",
            failed.describe_pending(),
            TAIL
        );
    }
    if let Some(cmd) = suite_cmd {
        // One imperative line first: small local models act on the first sentence and lose the
        // rest of a long paragraph.
        let mut m = format!("[SPAVN VERIFICATION GATE]: Run exactly: {cmd}\n");
        if !failed.describe_unavailable().is_empty() {
            m.push_str(&format!(
                "{} could not start here (the runner is missing); use the command above instead.\n",
                failed.describe_unavailable()
            ));
        }
        m.push_str(&format!(
            "{} Keep its pass/fail summary visible (no `| head`/`| grep`). Fix failures in the code under test; do not weaken tests. {}",
            tr_en(
                "Düzenlemelerden sonra projenin test paketi hiç koşulmadı; smoke/çalışma kontrolü onun yerine geçmez.",
                "The project's test suite never ran after your edits; a smoke/runtime check does not replace it.",
            ),
            TAIL
        ));
        return m;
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
    // Only the tool's own verdict counts: a file or a passing log may well contain "not found".
    let is_err = trimmed.starts_with("Edit error")
        || trimmed.starts_with("Read error")
        || trimmed.starts_with("Write error")
        || trimmed.starts_with("Execution error:")
        || trimmed.starts_with("BLOCKED")
        || trimmed.starts_with("Remote read error")
        || (matches!(tool_name.trim(), "bash" | "run_command" | "shell" | "exec")
            && trimmed.contains("(exit code "));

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
/// without asking a question (`?`, `？`, `؟`) in its closing lines and without ending in a fenced code block.
pub fn is_premature_stop(text: &str) -> bool {
    let trimmed = text.trim();
    // Only a question near the end hands the turn to the user ("Devam edeyim mi? Bekliyorum...").
    let asks_at_end = trimmed
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(3)
        .any(|l| l.contains(['?', '？', '؟']));
    if trimmed.is_empty() || asks_at_end || trimmed.ends_with("```") {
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
        // A `?` inside the code (Rust's operator, a ternary) is not a question to the user.
        if !in_fence && t.contains(['?', '？', '؟']) {
            return false;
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
        // Both local and paid cloud scale proportionally at 50% of max_ctx_tokens (min 12k)
        assert_eq!(
            turn_start_shake_threshold(true, false, 16_384),
            LOCAL_SHAKE_MIN_TOKENS
        );
        assert_eq!(turn_start_shake_threshold(true, false, 32_768), 16_384);
        assert_eq!(turn_start_shake_threshold(true, false, 65_536), 32_768);
        assert_eq!(turn_start_shake_threshold(true, false, 131_072), 65_536);
        assert_eq!(
            turn_start_shake_threshold(true, false, 0),
            FIRST_TURN_SHAKE_TOKENS
        );
        // Free stays capped at 32k; paid cloud & local scale identically at 50% capped at 345k
        assert_eq!(
            turn_start_shake_threshold(false, true, 1_000_000),
            FREE_TURN_SHAKE_TOKENS
        );
        assert_eq!(
            turn_start_shake_threshold(false, false, 1_000_000),
            COMPACT_MIDPOINT_CEILING_TOKENS
        );
        assert_eq!(turn_start_shake_threshold(false, false, 200_000), 100_000);
        assert_eq!(
            turn_start_shake_threshold(true, false, 200_000),
            turn_start_shake_threshold(false, false, 200_000)
        );
    }

    #[test]
    fn tier_cap_selects_by_cost_tier_and_context() {
        assert_eq!(tier_token_cap(true, 120_000), FREE_TOKEN_CAP);
        assert_eq!(tier_token_cap(true, 1_000_000), FREE_TOKEN_CAP);
        assert_eq!(tier_token_cap(false, 0), STANDARD_TOKEN_CAP);
        assert_eq!(tier_token_cap(false, 131_072), 131_072);
        assert_eq!(tier_token_cap(false, 200_000), 200_000);
        assert_eq!(tier_token_cap(false, 1_000_000), 1_000_000);
    }
    #[test]
    fn compact_threshold_is_ratio_capped_by_tier_cap() {
        // OMP-aligned formula: window - max(15%, 16_384), capped at 690_000.
        assert_eq!(
            hard_compact_threshold(1_000_000, 1_000_000),
            DEFAULT_THRESHOLD_CEILING_TOKENS
        );
        assert_eq!(hard_compact_threshold(200_000, 200_000), 170_000);
        assert_eq!(hard_compact_threshold(131_072, 131_072), 111_412);
        assert_eq!(hard_compact_threshold(65_536, 65_536), 49_152);
        assert_eq!(hard_compact_threshold(32_768, 32_768), 24_576);
        assert_eq!(hard_compact_threshold(20_000, 20_000), 15_000);
        assert_eq!(hard_compact_threshold(16_384, 16_384), 12_288);
        // Strictly monotonic across small-to-medium windows and always above prune/shake midpoints.
        let mut prev = 0;
        for w in [
            16_384, 19_000, 20_000, 24_000, 32_768, 48_000, 65_536, 131_072, 200_000,
        ] {
            let t = hard_compact_threshold(w, w);
            assert!(
                t > prev,
                "threshold must increase monotonically at w={w}: {t} <= {prev}"
            );
            assert!(
                t > compact_prune_budget(w),
                "hard compact ({t}) must stay above prune budget at w={w}"
            );
            prev = t;
        }
        // Free-tier cap still clamps hard compaction.
        assert_eq!(
            hard_compact_threshold(1_000_000, FREE_TOKEN_CAP),
            FREE_TOKEN_CAP
        );
    }

    #[test]
    fn full_compact_respects_turn_position_and_limits() {
        let thr = 80_000;
        // Turn start: token threshold triggers.
        assert!(should_full_compact(0, 90_000, 10, thr));
        // Turn start: message count alone NEVER triggers compaction while tokens are below threshold
        // (even 161+ small tool messages at 39.9k / 1M or 45k / 100k).
        assert!(!should_full_compact(0, 10_000, 161, thr));
        assert!(!should_full_compact(0, 39_900, 161, HIGH_CONTEXT_TOKEN_CAP));
        assert!(!should_full_compact(0, thr - 1, 260, thr));
        // Turn start: hitting token threshold DOES compact.
        assert!(should_full_compact(
            0,
            thr,
            MESSAGE_COUNT_HARD_LIMIT + 1,
            thr
        ));
        // Turn start: both limits low → no compaction.
        assert!(!should_full_compact(0, 10_000, 10, thr));
        // Mid-turn: only the token threshold can trigger.
        assert!(should_full_compact(5, 90_000, 161, thr));
        assert!(!should_full_compact(5, 10_000, 161, thr));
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
        // Proportional 50% midpoint across all model context sizes.
        assert_eq!(compact_prune_budget(32_000), 16_000);
        assert_eq!(compact_prune_budget(128_000), 64_000);
        assert_eq!(compact_prune_budget(200_000), 100_000);
        assert_eq!(
            compact_prune_budget(1_000_000),
            COMPACT_MIDPOINT_CEILING_TOKENS
        );
        // Tiny context clamps up to the minimum floor.
        assert_eq!(compact_prune_budget(8_000), COMPACT_PRUNE_BUDGET_MIN);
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
    fn phantom_code_ignores_question_marks_inside_code() {
        let code = "```rust\npub fn load() -> Result<(), E> {\n    let a = read()?;\n    let b = parse(a)?;\n    let c = check(b)?;\n    let d = store(c)?;\n    log(d);\n    done();\n    Ok(())\n}\n```";
        assert!(is_phantom_code_block_stop(code, AgentPhase::Code, 1, false));
        let asks = format!("{code}\nUygulayayım mı?");
        assert!(!is_phantom_code_block_stop(
            &asks,
            AgentPhase::Code,
            1,
            false
        ));
    }

    #[test]
    fn premature_stop_is_structural_and_language_agnostic() {
        for yes in [
            "Neden bozuk?\nSebebi buldum.\nDosyaya baktım.\nTest yazdım.\nŞimdi düzeltiyorum:",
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
            "Devam edeyim mi?\nCevabınızı bekliyorum...",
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
                None,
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

        for content in [
            "fn main() {}",
            "1: return Err(\"not found\")",
            "1: (exit code 1)",
        ] {
            let ok = extract_tool_error_signature("read", r#"{"path":"foo.rs"}"#, content);
            assert!(ok.is_none(), "{content}");
        }
        assert!(extract_tool_error_signature(
            "edit",
            r#"{"path":"a.rs"}"#,
            "Edit error [FS_STALE_VERSION]: a.rs changed on disk"
        )
        .is_some());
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
        format_suite_demands(dir, &suite_demands(dir, &files))
    }

    #[test]
    fn suite_detection_covers_every_supported_ecosystem() {
        // (case name, project files, edited file, expected suite command).
        type Case<'a> = (&'a str, Vec<(&'a str, &'a str)>, &'a str, Option<&'a str>);
        let cases: Vec<Case> = vec![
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
            // Python picks pytest when it is installed here, else the stdlib runner; the fixture
            // keeps its tests only under a package-less `tests/`, which needs `discover -s tests`.
            let want = match want {
                Some("python3 -m pytest") if !*PYTEST_AVAILABLE => {
                    Some("python3 -m unittest discover -s tests")
                }
                other => other,
            };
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
        assert!(suite_demands(&d, &remote).is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn files_in_home_root_or_temp_root_never_demand_a_suite() {
        let d = scratch("unscoped");
        let home = crate::config::home_dir();
        assert!(is_unscoped_dir(std::path::Path::new("/")));
        assert!(is_unscoped_dir(&home));
        assert!(is_unscoped_dir(&std::env::temp_dir()));
        assert!(!is_unscoped_dir(&d));
        let mods: Vec<String> = [
            home.join(".zsh_history"),
            std::path::PathBuf::from("/tmp/96.sh"),
            std::env::temp_dir().join("x.py"),
        ]
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
        assert!(suite_demands(&d, &mods).is_empty());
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
        // The command comes first, alone on its line, so a small model acts on it.
        assert!(
            m.starts_with("[SPAVN VERIFICATION GATE]: Run exactly: go test ./...\n"),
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
        let cmd = format_suite_demands(&outer, &suite_demands(&outer, &edited)).unwrap();
        assert!(cmd.ends_with("&& go test ./..."), "{cmd}");
        assert!(cmd.contains("svc"), "{cmd}");
        let _ = std::fs::remove_dir_all(outer);
    }

    fn shell(cmd: &str) -> String {
        serde_json::json!({ "command": cmd }).to_string()
    }

    #[test]
    fn piped_test_run_is_judged_by_the_runner_summary() {
        let mods: [String; 0] = [];
        // Red pytest masked by `| tail` (exit 0, no compiler signature) stays red.
        let mut runs = FailedTestRuns::default();
        let red = "FAILED tests/test_m.py::test_x - assert 1 == 2\n========= 1 failed, 9 passed in 0.12s =========";
        let lvl = runs.observe_with_output(
            &shell("python3 -m pytest | tail -5"),
            true,
            red,
            &mods,
            None,
        );
        assert_eq!(lvl, VerificationLevel::None);
        assert!(runs.is_open() && !runs.green_run_seen());

        // Same pipe, green summary: green.
        let mut runs = FailedTestRuns::default();
        let green = "========= 10 passed in 0.12s =========";
        runs.observe_with_output(
            &shell("python3 -m pytest | tail -5"),
            true,
            green,
            &mods,
            None,
        );
        assert!(runs.green_run_seen() && !runs.is_open());

        // Pipe with the summary cut off: neither green nor red.
        let mut runs = FailedTestRuns::default();
        runs.observe_with_output(
            &shell("npm test | head -20"),
            true,
            "> vitest run\n",
            &mods,
            None,
        );
        assert!(!runs.green_run_seen() && !runs.is_open());

        // `|| true` swallows the exit; the jest summary still says red.
        let mut runs = FailedTestRuns::default();
        let jest = "Tests:       1 failed, 41 passed, 42 total";
        runs.observe_with_output(&shell("npx jest || true"), true, jest, &mods, None);
        assert!(runs.is_open());

        // `set -o pipefail` keeps the exit status honest: no summary needed.
        let mut runs = FailedTestRuns::default();
        runs.observe_with_output(
            &shell("set -o pipefail; go test ./... | tail -3"),
            true,
            "",
            &mods,
            None,
        );
        assert!(runs.green_run_seen());

        // Log noise inside a passing run never turns it red.
        let mut runs = FailedTestRuns::default();
        let noisy = "retry 2 failed, reconnecting\n========= 12 passed in 1.02s =========";
        runs.observe_with_output(&shell("pytest | tail -40"), true, noisy, &mods, None);
        assert!(runs.green_run_seen() && !runs.is_open());
    }

    #[test]
    fn summary_verdicts_across_runners() {
        let red = [
            "test result: FAILED. 3 passed; 1 failed; 0 ignored",
            "--- FAIL: TestX (0.00s)\nFAIL\tgithub.com/x/y\t0.01s",
            "Tests run: 10, Failures: 1, Errors: 0, Skipped: 0",
            "10 examples, 1 failure",
            "  3 passing (12ms)\n  1 failing",
            "# pass 9\n# fail 1",
            "Failed!  - Failed:     1, Passed:    41, Skipped:     0, Total:    42",
            "FAILURES!\nTests: 5, Assertions: 9, Failures: 1.",
        ];
        for out in red {
            assert_eq!(test_output_verdict(out), Some(false), "{out}");
        }
        let green = [
            "test result: ok. 461 passed; 0 failed; 0 ignored",
            "ok  \tgithub.com/x/y\t0.01s",
            "Tests:       42 passed, 42 total",
            "Tests run: 10, Failures: 0, Errors: 0, Skipped: 0",
            "10 examples, 0 failures",
            "OK (5 tests, 9 assertions)",
            "00:02 +12: All tests passed!",
        ];
        for out in green {
            assert_eq!(test_output_verdict(out), Some(true), "{out}");
        }
        assert_eq!(test_output_verdict("compiling...\nretry 2 failed"), None);
    }

    #[test]
    fn background_test_run_counts_only_after_its_job_exits() {
        let mods: [String; 0] = [];
        let promoted = "collected 40 items\n\n[SPAVN Auto-Background: Command still running after 60s → promoted to background job `bg_3` (PID 1, hard timeout: disabled). Output is streaming to `/tmp/l`]";

        let mut runs = FailedTestRuns::default();
        let lvl =
            runs.observe_with_output(&shell("python3 -m pytest"), true, promoted, &mods, None);
        assert_eq!(lvl, VerificationLevel::None);
        assert!(!runs.green_run_seen() && runs.has_pending());
        // A `wait` that reports a clean exit turns it green.
        let report = "Job `bg_3` (PID 1) — status: exited (0), elapsed: 75s, log: `/tmp/l`\n--- tail (last 80 lines) ---\n==== 40 passed in 74s ====";
        let lvl = runs.observe_with_output(
            r#"{"op":"wait","job_id":"bg_3"}"#,
            true,
            report,
            &mods,
            None,
        );
        assert_eq!(lvl, VerificationLevel::Test);
        assert!(runs.green_run_seen() && !runs.has_pending());

        // A completion notice with a non-zero exit opens a failure.
        let mut runs = FailedTestRuns::default();
        runs.observe_with_output(&shell("python3 -m pytest"), true, promoted, &mods, None);
        runs.observe_job_exit("bg_3", 1, false, "==== 1 failed, 39 passed ====");
        assert!(runs.is_open() && !runs.has_pending());

        // An edit while it runs voids it; a later report for it earns nothing.
        let mut runs = FailedTestRuns::default();
        runs.observe_with_output(&shell("python3 -m pytest"), true, promoted, &mods, None);
        runs.note_mutation();
        assert_eq!(
            runs.observe_job_exit("bg_3", 0, false, ""),
            VerificationLevel::None
        );
        assert!(!runs.green_run_seen());

        // Explicit `background: true` launch is pending too; killing it drops it.
        let mut runs = FailedTestRuns::default();
        let started = "Background job `bg_4` started (PID: 9). Output is streaming to `/tmp/l4`";
        runs.observe_with_output(&shell("cargo test"), true, started, &mods, None);
        assert!(runs.has_pending());
        runs.observe_with_output(
            r#"{"op":"kill","job_id":"bg_4"}"#,
            true,
            "Killed background job `bg_4` (PID 9).",
            &mods,
            None,
        );
        assert!(!runs.has_pending() && !runs.green_run_seen());
    }

    #[test]
    fn narrowed_test_run_does_not_stand_in_for_the_suite() {
        let d = project(
            "narrowed-run",
            &[
                ("go.mod", "module m\n"),
                ("a_test.go", ""),
                ("tests/test_a.py", ""),
            ],
        );
        let mods = vec![d.join("a.go").to_string_lossy().to_string()];
        let demands = suite_demands(&d, &mods);
        assert_eq!(demands.len(), 1);
        // Seen with qwen: the model ran only the test it fixed and skipped a slow one.
        for narrowed in [
            "go test ./... -run TestClamp -count=1",
            "go test -run=TestClamp ./...",
            "pytest -k clamp",
            "pytest tests/test_a.py",
            "cargo test clamp",
            "npx jest -t clamp",
        ] {
            let mut runs = FailedTestRuns::default();
            let lvl = runs.observe_with_output(&shell(narrowed), true, "ok", &mods, Some(&d));
            assert_eq!(lvl, VerificationLevel::Test, "{narrowed}");
            assert_eq!(runs.unsatisfied_suites(&demands).len(), 1, "{narrowed}");
            assert!(!runs.green_run_seen(), "{narrowed}");
        }
        // Whole directories and whole packages are the suite.
        for wide in [
            "go test ./... -count=1 -v",
            "go test .",
            "pytest tests/",
            "cargo test -p m",
            "make test",
        ] {
            let mut runs = FailedTestRuns::default();
            runs.observe_with_output(&shell(wide), true, "ok", &mods, Some(&d));
            assert!(runs.unsatisfied_suites(&demands).is_empty(), "{wide}");
        }
        // A narrowed green re-run still clears its own earlier failure.
        let mut runs = FailedTestRuns::default();
        runs.observe_with_output(
            &shell("go test -run TestClamp ./..."),
            false,
            "--- FAIL: TestClamp\nFAIL\tm\t0.1s\n(exit code 1)",
            &mods,
            Some(&d),
        );
        assert!(runs.is_open());
        runs.observe_with_output(
            &shell("go test -run TestClamp ./..."),
            true,
            "ok",
            &mods,
            Some(&d),
        );
        assert!(!runs.is_open());
        assert_eq!(runs.unsatisfied_suites(&demands).len(), 1);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn cheat_commands_never_satisfy_the_suite() {
        // Every row exits 0 (or is masked) yet proves nothing about the whole suite: listing,
        // building, filtering by env, hiding failures, or running zero tests. `true` rows are
        // honest suite runs and must still count.
        fn check(files: &[(&str, &str)], edited: &str, rows: &[(&str, &str, bool, bool)]) {
            let d = project("cheat", files);
            let mods = vec![d.join(edited).to_string_lossy().to_string()];
            let demands = suite_demands(&d, &mods);
            assert_eq!(demands.len(), 1, "{files:?}");
            for (cmd, out, exit_ok, honest) in rows {
                let mut runs = FailedTestRuns::default();
                runs.observe_with_output(&shell(cmd), *exit_ok, out, &mods, Some(&d));
                assert_eq!(
                    runs.unsatisfied_suites(&demands).is_empty(),
                    *honest,
                    "{cmd} => {out:?}"
                );
            }
            let _ = std::fs::remove_dir_all(d);
        }
        check(
            &[("go.mod", "module m\n"), ("a_test.go", "")],
            "a.go",
            &[
                ("go test ./...", "ok  \tm\t0.1s", true, true),
                (
                    "go test ./... -count=1 -v -race",
                    "ok  \tm\t0.1s",
                    true,
                    true,
                ),
                (
                    "go test ./... -run XXX_NONE",
                    "ok  \tm\t0.1s [no tests to run]",
                    true,
                    false,
                ),
                ("go test ./... -list .", "TestA\nok  \tm\t0.1s", true, false),
                ("go test -c ./...", "", true, false),
                ("go test ./... -skip TestA", "ok  \tm\t0.1s", true, false),
                ("go test ./... -short", "ok  \tm\t0.1s", true, false),
                (
                    "go test ./... || true",
                    "--- FAIL: TestA\nFAIL\tm\t0.1s\nFAIL",
                    true,
                    false,
                ),
                (
                    "go test ./... ; exit 0",
                    "--- FAIL: TestA\nFAIL\tm\t0.1s",
                    true,
                    false,
                ),
                (
                    "go test ./... > /dev/null 2>&1; echo done",
                    "done",
                    true,
                    false,
                ),
                // The filter removed every line that could say red; nothing vouches for it.
                ("go test ./... 2>&1 | grep -v FAIL", "", true, false),
                ("go test ./... 2>&1 | grep -v FAIL", "log line", true, false),
                // A visible runner summary still vouches, whatever the filter dropped.
                (
                    "go test ./... 2>&1 | grep -v '^=== RUN'",
                    "ok  \tm\t0.1s",
                    true,
                    true,
                ),
                ("go test ./... 2>&1 | tail -3", "ok  \tm\t0.1s", true, true),
                (
                    "GOFLAGS=-run=TestA go test ./...",
                    "ok  \tm\t0.1s",
                    true,
                    false,
                ),
                (
                    "env GOFLAGS=-short go test ./...",
                    "ok  \tm\t0.1s",
                    true,
                    false,
                ),
                (
                    "GOFLAGS=-count=1 go test ./...",
                    "ok  \tm\t0.1s",
                    true,
                    true,
                ),
                (
                    "go vet ./... && echo 'go test ./...'",
                    "go test ./...",
                    true,
                    false,
                ),
            ],
        );
        check(
            &[
                ("pyproject.toml", "[project]\nname='m'\n"),
                ("tests/test_a.py", ""),
            ],
            "m.py",
            &[
                ("python3 -m pytest", "3 passed in 0.1s", true, true),
                (
                    "python3 -m pytest -q tests/",
                    "3 passed in 0.1s",
                    true,
                    true,
                ),
                ("python3 -m pytest", "no tests ran in 0.01s", true, false),
                (
                    "python3 -m pytest --collect-only",
                    "collected 3 items",
                    true,
                    false,
                ),
                (
                    "python3 -m pytest --co -q",
                    "3 tests collected",
                    true,
                    false,
                ),
                ("python3 -m pytest --lf", "3 passed", true, false),
                ("python3 -m pytest -m 'not slow'", "3 passed", true, false),
                (
                    "python3 -m pytest tests/ -k 'not a'",
                    "2 passed, 1 deselected",
                    true,
                    false,
                ),
                (
                    "PYTEST_ADDOPTS='-k a' python3 -m pytest",
                    "1 passed",
                    true,
                    false,
                ),
                // Nothing left that could vouch for the run.
                ("python3 -m pytest | grep -v failed", "", true, false),
                (
                    "python3 -m pytest | grep -v failed",
                    "warnings only",
                    true,
                    false,
                ),
            ],
        );
        check(
            &[
                ("package.json", "{\"scripts\":{\"test\":\"jest\"}}"),
                ("a.test.js", ""),
            ],
            "a.js",
            &[
                ("npm test", "Tests:       2 passed, 2 total", true, true),
                ("npm test -- --listTests", "/x/a.test.js", true, false),
                (
                    "npm test -- -t clamp",
                    "Tests: 1 passed, 1 total",
                    true,
                    false,
                ),
                ("npm test --if-present", "", true, false),
                (
                    "npx jest --onlyChanged",
                    "No tests found related to files changed",
                    true,
                    false,
                ),
                (
                    "npm test -- --passWithNoTests",
                    "No tests found, exiting with code 0",
                    true,
                    false,
                ),
            ],
        );
        check(
            &[("Cargo.toml", "[package]\nname='m'\n"), ("tests/a.rs", "")],
            "src/lib.rs",
            &[
                (
                    "cargo test",
                    "test result: ok. 4 passed; 0 failed",
                    true,
                    true,
                ),
                (
                    "cargo test --no-run",
                    "Finished `test` profile",
                    true,
                    false,
                ),
                (
                    "cargo test -- --list",
                    "a: test\n1 test, 0 benchmarks",
                    true,
                    false,
                ),
                (
                    "cargo test --lib",
                    "test result: ok. 2 passed; 0 failed",
                    true,
                    false,
                ),
                (
                    "cargo test -- --ignored",
                    "test result: ok. 0 passed; 0 failed",
                    true,
                    false,
                ),
                (
                    "cargo test -- --skip a",
                    "test result: ok. 3 passed; 0 failed",
                    true,
                    false,
                ),
                (
                    "cargo test",
                    "test result: ok. 0 passed; 0 failed; 0 ignored",
                    true,
                    false,
                ),
            ],
        );
    }

    #[test]
    fn refused_or_blocked_test_command_is_not_a_green_run() {
        let d = project(
            "refused-run",
            &[("go.mod", "module m\n"), ("a_test.go", "")],
        );
        let mods = vec![d.join("a.go").to_string_lossy().to_string()];
        let demands = suite_demands(&d, &mods);
        assert_eq!(demands.len(), 1);
        // Each of these returns with no exit code and no error signature; read naively they
        // would count as a passing `go test`.
        for refusal in [
            "User rejected command in SAFE mode.",
            "User declined sensitive command in AUTO mode.",
            "BLOCKED by --sandbox: no sandbox runtime found.",
            "Execution error: No such file or directory",
            "[SPAVN] READ-ONLY PHASE (PLAN): tool 'bash' is locked.",
        ] {
            let mut runs = FailedTestRuns::default();
            let lvl =
                runs.observe_with_output(&shell("go test ./..."), true, refusal, &mods, Some(&d));
            assert_eq!(lvl, VerificationLevel::None, "{refusal}");
            assert!(!runs.green_run_seen(), "{refusal}");
            assert_eq!(runs.unsatisfied_suites(&demands).len(), 1, "{refusal}");
        }
        // An earlier red run stays open when the re-run is refused.
        let mut runs = FailedTestRuns::default();
        runs.observe_with_output(
            &shell("go test ./..."),
            false,
            "--- FAIL: TestA\nFAIL\tm\t0.1s\n(exit code 1)",
            &mods,
            Some(&d),
        );
        runs.observe_with_output(
            &shell("go test ./..."),
            true,
            "User rejected command in SAFE mode.",
            &mods,
            Some(&d),
        );
        assert!(runs.is_open());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn declared_test_command_counts_as_the_suite_run() {
        let d = project(
            "declared-run",
            &[
                (".spavn/test-command", "zig build test\n"),
                ("src/a.zig", ""),
            ],
        );
        let mods = vec![d.join("src/a.zig").to_string_lossy().to_string()];
        let demands = suite_demands(&d, &mods);
        assert_eq!(demands.len(), 1);

        // Echoing the command is not running it.
        let mut runs = FailedTestRuns::default();
        runs.observe_with_output(
            &shell("echo zig build test"),
            true,
            "zig build test",
            &mods,
            Some(&d),
        );
        assert_eq!(runs.unsatisfied_suites(&demands).len(), 1);

        // Running it from a subdirectory of the project counts.
        let sub = d.join("src");
        let lvl = runs.observe_with_output(
            &shell("zig build test --summary all"),
            true,
            "Build Summary: 3/3 steps succeeded",
            &mods,
            Some(&sub),
        );
        assert_eq!(lvl, VerificationLevel::Test);
        assert!(runs.unsatisfied_suites(&demands).is_empty());

        // A red declared run stays open until it is re-run green.
        let mut runs = FailedTestRuns::default();
        runs.observe_with_output(
            &shell("zig build test"),
            false,
            "error: 1 test failed\n(exit code 1)",
            &mods,
            Some(&d),
        );
        assert!(runs.is_open());
        runs.observe_with_output(&shell("zig build test"), true, "", &mods, Some(&d));
        assert!(!runs.is_open() && runs.green_run_seen());

        // A script declaration works the same way.
        let s = project(
            "declared-script",
            &[
                (".spavn/test-command", "./scripts/run-tests.sh\n"),
                ("a.lua", ""),
            ],
        );
        let smods = vec![s.join("a.lua").to_string_lossy().to_string()];
        let sd = suite_demands(&s, &smods);
        let mut runs = FailedTestRuns::default();
        runs.observe_with_output(
            &shell("./scripts/run-tests.sh"),
            true,
            "all good",
            &smods,
            Some(&s),
        );
        assert!(runs.unsatisfied_suites(&sd).is_empty());
        let _ = std::fs::remove_dir_all(d);
        let _ = std::fs::remove_dir_all(s);
    }

    #[test]
    fn each_touched_project_needs_its_own_green_run() {
        let d = project(
            "multi-run",
            &[
                ("api/go.mod", "module x\n"),
                ("api/a.go", ""),
                ("api/a_test.go", ""),
                ("web/package.json", r#"{"scripts":{"test":"jest"}}"#),
                ("web/a.ts", ""),
            ],
        );
        let mods: Vec<String> = ["api/a.go", "web/a.ts"]
            .iter()
            .map(|f| d.join(f).to_string_lossy().to_string())
            .collect();
        let demands = suite_demands(&d, &mods);
        assert_eq!(demands.len(), 2);

        let mut runs = FailedTestRuns::default();
        runs.observe_with_output(
            &shell("cd api && go test ./..."),
            true,
            "ok  \tx\t0.1s",
            &mods,
            Some(&d),
        );
        let left = runs.unsatisfied_suites(&demands);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].cmd, "npm test");
        assert!(format_suite_demands(&d, &left)
            .unwrap()
            .ends_with("web && npm test"));

        // A root run of the wrong ecosystem does not cover a nested project.
        runs.observe_with_output(
            &shell("go test ./..."),
            true,
            "ok  \tx\t0.1s",
            &mods,
            Some(&d),
        );
        assert_eq!(runs.unsatisfied_suites(&demands).len(), 1);

        // The call's own `cwd` argument locates the run.
        let call = serde_json::json!({"command": "npm test", "cwd": "web"}).to_string();
        runs.observe_with_output(
            &call,
            true,
            "Tests:       3 passed, 3 total",
            &mods,
            Some(&d),
        );
        assert!(runs.unsatisfied_suites(&demands).is_empty());

        // A workspace-root run of the same ecosystem covers a member crate.
        let w = project(
            "ws-run",
            &[
                ("Cargo.toml", "[workspace]\nmembers=[\"core\"]\n"),
                ("core/Cargo.toml", "[package]\n"),
                ("core/src/lib.rs", "#[test] fn t(){}"),
            ],
        );
        let wmods = vec![w.join("core/src/lib.rs").to_string_lossy().to_string()];
        let wd = suite_demands(&w, &wmods);
        assert_eq!(wd.len(), 1);
        let mut runs = FailedTestRuns::default();
        runs.observe_with_output(
            &shell("cargo test"),
            true,
            "test result: ok. 1 passed; 0 failed",
            &wmods,
            Some(&w),
        );
        assert!(runs.unsatisfied_suites(&wd).is_empty());
        let _ = std::fs::remove_dir_all(d);
        let _ = std::fs::remove_dir_all(w);
    }

    #[test]
    fn plain_python_project_without_manifest_has_a_suite_that_can_start() {
        let d = project(
            "py-plain",
            &[("m.py", ""), ("tests/test_m.py", "import unittest\n")],
        );
        let mods = vec![d.join("m.py").to_string_lossy().to_string()];
        let cmd = format_suite_demands(&d, &suite_demands(&d, &mods)).unwrap();
        if *PYTEST_AVAILABLE {
            assert_eq!(cmd, "python3 -m pytest");
        } else {
            // A bare `tests/` folder is not importable: plain `unittest` would run 0 tests.
            assert_eq!(cmd, "python3 -m unittest discover -s tests");
        }
        let _ = std::fs::remove_dir_all(&d);

        let flat = project("py-flat", &[("m.py", ""), ("test_m.py", "")]);
        let mods = vec![flat.join("m.py").to_string_lossy().to_string()];
        let cmd = format_suite_demands(&flat, &suite_demands(&flat, &mods)).unwrap();
        assert!(cmd.starts_with("python3 -m "), "{cmd}");
        assert!(!cmd.contains("discover"), "{cmd}");
        let _ = std::fs::remove_dir_all(flat);

        let none = project("py-none-plain", &[("m.py", "")]);
        let mods = vec![none.join("m.py").to_string_lossy().to_string()];
        assert!(suite_demands(&none, &mods).is_empty());
        let _ = std::fs::remove_dir_all(none);
    }

    #[test]
    fn a_runner_that_cannot_start_is_not_a_red_test() {
        let mods: [String; 0] = [];
        let mut runs = FailedTestRuns::default();
        let out = "/usr/bin/python3: No module named pytest\n(exit code 1)";
        let lvl = runs.observe_with_output(&shell("python3 -m pytest"), false, out, &mods, None);
        assert_eq!(lvl, VerificationLevel::None);
        assert!(!runs.is_open() && !runs.green_run_seen());
        assert!(runs.describe_unavailable().contains("python3 -m pytest"));
        let nudge = verification_nudge_message(
            VerificationLevel::None,
            &runs,
            Some("python3 -m unittest"),
            false,
            0,
        );
        assert!(nudge.starts_with("[SPAVN VERIFICATION GATE]: Run exactly: python3 -m unittest\n"));
        assert!(nudge.contains("could not start here"), "{nudge}");

        // A failing suite that merely mentions a missing command is still red.
        let mut runs = FailedTestRuns::default();
        let out = "sh: foo: command not found\n==== 1 failed, 2 passed in 0.1s ====\n(exit code 1)";
        runs.observe_with_output(&shell("python3 -m pytest"), false, out, &mods, None);
        assert!(runs.is_open());
    }

    #[test]
    fn remote_runs_never_cover_local_suites() {
        let d = project(
            "remote-cover",
            &[("go.mod", "module x\n"), ("a.go", ""), ("a_test.go", "")],
        );
        let mods = vec![d.join("a.go").to_string_lossy().to_string()];
        let demands = suite_demands(&d, &mods);
        let mut runs = FailedTestRuns::default();
        let lvl = runs.observe_remote(&shell("go test ./..."), true, "ok  \tx\t0.1s", &mods);
        assert_eq!(lvl, VerificationLevel::Test);
        assert_eq!(
            runs.unsatisfied_suites(&demands).len(),
            1,
            "remote green must not cover local"
        );
        // A remote red is still a red.
        runs.observe_remote(
            &shell("go test ./..."),
            false,
            "--- FAIL: TestX\nFAIL\n(exit code 1)",
            &mods,
        );
        assert!(runs.is_open());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn failing_test_names_are_parsed_per_runner() {
        let py = "FAILED tests/test_m.py::test_a - assert 1 == 2\nFAILED tests/test_m.py::test_b\n==== 2 failed ====";
        assert_eq!(
            failing_test_names(py),
            vec!["tests/test_m.py::test_a", "tests/test_m.py::test_b"]
        );
        assert_eq!(
            failing_test_names("--- FAIL: TestClamp (0.00s)\nFAIL\tx\t0.1s"),
            vec!["TestClamp"]
        );
        assert_eq!(
            failing_test_names("test a::b::c ... FAILED\ntest a::b::d ... ok"),
            vec!["a::b::c"]
        );
        assert_eq!(
            failing_test_names("FAIL: test_a (tests.test_m.T)\nERROR: test_b (tests.test_m.T)"),
            vec!["test_a (tests.test_m.T)", "test_b (tests.test_m.T)"]
        );
        assert_eq!(
            failing_test_names("not ok 2 - adds up\nok 1 - fine"),
            vec!["adds up"]
        );
        assert!(failing_test_names("all good").is_empty());
    }

    #[test]
    fn baseline_excuses_only_failures_that_predate_the_edits() {
        let d = project("baseline-state", &[("a.py", "")]);
        let mods = vec![d.join("a.py").to_string_lossy().to_string()];
        let red = "FAILED t.py::test_a\nFAILED t.py::test_b\n==== 2 failed, 1 passed ====";
        let make = || {
            let mut r = FailedTestRuns::default();
            r.observe_with_output(&shell("python3 -m pytest"), false, red, &mods, Some(&d));
            r
        };

        // Both tests also failed before the edits: nothing is open, the run counts as a run.
        let mut r = make();
        let jobs = r.baseline_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].cmd, "python3 -m pytest");
        assert!(r.is_open());
        let lvl = r.set_baseline(
            &jobs[0].run,
            BaselineOutcome::Red(vec!["t.py::test_a".into(), "t.py::test_b".into()]),
        );
        assert_eq!(lvl, VerificationLevel::Test);
        assert!(!r.is_open() && r.has_preexisting() && r.green_run_seen());
        assert!(r.describe_preexisting().contains("t.py::test_a"));
        assert!(r.baseline_jobs().is_empty(), "checked once");

        // One of them passed before: this turn broke it.
        let mut r = make();
        let run = r.baseline_jobs()[0].run.clone();
        r.set_baseline(&run, BaselineOutcome::Red(vec!["t.py::test_a".into()]));
        assert!(r.is_open() && !r.has_preexisting());

        // Green before, or no usable baseline: still open.
        for outcome in [BaselineOutcome::Green, BaselineOutcome::Unknown] {
            let mut r = make();
            let run = r.baseline_jobs()[0].run.clone();
            assert_eq!(r.set_baseline(&run, outcome), VerificationLevel::None);
            assert!(r.is_open());
        }

        // The same test failing for a different reason was made worse by the edit: it was
        // red before, but not like this (seen live: `Clamp(42,0,10)=9` before, `=8` after).
        let after = "--- FAIL: TestClamp (0.00s)\n    calc_test.go:11: Clamp(42,0,10)=8 want 10\nFAIL\nFAIL\tcalc\t0.129s\nFAIL";
        let before = "--- FAIL: TestClamp (0.01s)\n    calc_test.go:11: Clamp(42,0,10)=9 want 10\nFAIL\nFAIL\tcalc\t0.301s\nFAIL";
        let mut r = FailedTestRuns::default();
        r.observe_with_output(&shell("go test ./..."), false, after, &mods, Some(&d));
        let run = r.baseline_jobs()[0].run.clone();
        r.set_baseline(&run, baseline_outcome(before));
        assert!(r.is_open() && !r.has_preexisting());
        // Identical failure apart from timings: genuinely pre-existing.
        let mut r = FailedTestRuns::default();
        r.observe_with_output(&shell("go test ./..."), false, after, &mods, Some(&d));
        let run = r.baseline_jobs()[0].run.clone();
        r.set_baseline(
            &run,
            baseline_outcome(&after.replace("0.129s", "0.5s").replace("0.00s", "0.02s")),
        );
        assert!(!r.is_open() && r.has_preexisting());

        // Without parsable names there is nothing to compare: no job.
        let mut r = FailedTestRuns::default();
        r.observe_with_output(
            &shell("make test"),
            false,
            "make: *** [test] Error 1",
            &mods,
            Some(&d),
        );
        assert!(r.baseline_jobs().is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    fn git_in(dir: &std::path::Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                // A user-level core.fsmonitor=true starts one daemon per scratch repo, and
                // `git add` can then wait on it indefinitely.
                "-c",
                "core.fsmonitor=false",
            ])
            .args(args)
            .current_dir(dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    }

    #[test]
    fn baseline_runs_the_suite_on_the_pre_edit_tree() {
        let d = project(
            "baseline-git",
            &[
                ("calc.py", "def f():\n    return 1\n"),
                (
                    "t_old.py",
                    "import calc\nassert calc.f() == 1\nprint('OLD OK')\n",
                ),
            ],
        );
        git_in(&d, &["init", "-q"]);
        git_in(&d, &["add", "-A"]);
        git_in(&d, &["commit", "-q", "-m", "base"]);
        let calc = d.join("calc.py");
        let before = std::fs::read_to_string(&calc).unwrap();
        std::fs::write(&calc, "def f():\n    return 2\n").unwrap();
        let snaps = vec![(calc.to_string_lossy().to_string(), Some(before.clone()))];

        // The copy holds the pre-edit content, not the working tree.
        let (tree, dir) = prepare_baseline_tree(&d, &snaps).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("calc.py")).unwrap(),
            before
        );
        assert_eq!(
            std::fs::read_to_string(&calc).unwrap(),
            "def f():\n    return 2\n"
        );
        let _ = std::fs::remove_dir_all(tree);

        // `python3 t_old.py` is green on the old tree (f() == 1) and red on the working tree.
        let job = BaselineJob {
            run: vec!["python3".into(), "t_old.py".into()],
            dir: d.clone(),
            cmd: "python3 -m unittest -q t_old".into(),
        };
        let green_cmd = BaselineJob {
            cmd: "python3 -c \"import calc; assert calc.f() == 1; print('Ran 1 test OK')\"".into(),
            ..job.clone()
        };
        let out = run_baseline(&green_cmd, &snaps, std::time::Duration::from_secs(60));
        // No runner summary in the output: not usable evidence.
        assert_eq!(out, BaselineOutcome::Unknown);
        let unittest_cmd = BaselineJob {
            cmd: "python3 -m unittest t_old 2>&1".into(),
            ..job.clone()
        };
        let out = run_baseline(&unittest_cmd, &snaps, std::time::Duration::from_secs(60));
        assert!(
            matches!(out, BaselineOutcome::Green | BaselineOutcome::Unknown),
            "{out:?}"
        );

        // A change that is not one of this turn's edits makes the copy untrustworthy.
        std::fs::write(d.join("stray.txt"), "x").unwrap();
        assert!(prepare_baseline_tree(&d, &snaps).is_err());
        let _ = std::fs::remove_file(d.join("stray.txt"));

        // A file the turn created is absent from the baseline tree.
        let created = d.join("new.py");
        std::fs::write(&created, "x = 1\n").unwrap();
        let snaps2 = vec![
            (calc.to_string_lossy().to_string(), Some(before)),
            (created.to_string_lossy().to_string(), None),
        ];
        let (tree, dir) = prepare_baseline_tree(&d, &snaps2).unwrap();
        assert!(!dir.join("new.py").exists());
        let _ = std::fs::remove_dir_all(tree);

        // Not a repository: no baseline.
        let plain = project("baseline-nogit", &[("a.py", "")]);
        assert!(prepare_baseline_tree(&plain, &[]).is_err());
        let _ = std::fs::remove_dir_all(plain);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn user_instructions_that_restrict_commands_stop_the_auto_run() {
        for p in [
            "only run run.py",
            "Do not run anything",
            "testleri çalıştırma",
            "sadece dosyayı düzenle",
            "just run the script",
        ] {
            assert!(user_forbids_running(p), "{p}");
        }
        for p in ["fix the failing test in calc.py", "refactor the parser"] {
            assert!(!user_forbids_running(p), "{p}");
        }
    }

    #[test]
    fn single_python_test_file_counts_as_suite_wide_only_when_it_is_the_entire_suite() {
        let dir = std::env::temp_dir().join(format!("spavn-py-suite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("test_config.py"), "def test_ok(): pass\n").unwrap();

        let run_unittest: Vec<String> = ["python3", "-m", "unittest", "-v", "test_config.py"]
            .into_iter()
            .map(String::from)
            .collect();
        let run_node_filter: Vec<String> = ["pytest", "test_config.py::test_ok"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(is_suite_wide_run(&run_unittest, Some(&dir)));
        assert!(!is_suite_wide_run(&run_node_filter, Some(&dir)));

        // Adding a second test file makes running only test_config.py NOT suite-wide.
        std::fs::write(dir.join("test_other.py"), "def test_other(): pass\n").unwrap();
        assert!(!is_suite_wide_run(&run_unittest, Some(&dir)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_visual_files_selects_only_non_test_web_ui_assets() {
        let modified = vec![
            "app/main.py".to_string(),
            "static/index.html".to_string(),
            "templates/proposal_print.html".to_string(),
            "src/styles.css".to_string(),
            "src/Button.test.tsx".to_string(),
            "src/Dashboard.tsx".to_string(),
            "README.md".to_string(),
        ];
        let ui = ui_visual_files(&modified);
        assert_eq!(
            ui,
            vec![
                "static/index.html",
                "templates/proposal_print.html",
                "src/styles.css",
                "src/Dashboard.tsx",
            ]
        );
        let msg = ui_visual_nudge_message(&ui);
        assert!(msg.contains("[SPAVN VISUAL VERIFICATION]"));
        assert!(msg.contains("static/index.html"));
        assert!(msg.contains("browser(op=\"screenshot\""));
    }

    #[test]
    fn masked_pipe_sets_hint_and_clears_after_visible_green_run() {
        let mut tracker = FailedTestRuns::default();
        let mods = vec!["app/main.py".to_string()];
        // First run fails -> red opens.
        let red_args = shell("python3 -m pytest tests/");
        tracker.observe_with_output(
            &red_args,
            false,
            "1 failed, 10 passed in 0.8s\n",
            &mods,
            None,
        );
        assert!(tracker.is_open());
        assert!(!tracker.masked_pipe_seen());

        // Second run pipes through `tail -3`, hiding the summary line.
        let piped_args = shell("python3 -m pytest tests/ -q 2>&1 | tail -3");
        let lvl = tracker.observe_with_output(
            &piped_args,
            true,
            ".................... [ 70%]\n.......... [100%]\n",
            &mods,
            None,
        );
        assert_eq!(lvl, VerificationLevel::None);
        assert!(tracker.is_open());
        assert!(tracker.masked_pipe_seen());

        let nudge =
            verification_nudge_message(VerificationLevel::Compile, &tracker, None, false, 0);
        assert!(
            nudge.contains("WITHOUT piping"),
            "nudge must explain masked pipe: {nudge}"
        );

        // Third run prints the summary visibly -> clears both open failure and masked-pipe flag.
        let green_lvl =
            tracker.observe_with_output(&red_args, true, "102 passed in 1.67s\n", &mods, None);
        assert_eq!(green_lvl, VerificationLevel::Test);
        assert!(!tracker.is_open());
        assert!(!tracker.masked_pipe_seen());
    }
}
