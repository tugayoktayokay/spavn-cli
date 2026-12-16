use crate::config::spavn_dir;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const CYAN: &str = "\x1b[36m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";

pub fn project_slug(cwd: &str) -> String {
    Path::new(cwd)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("default")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Converts Unix epoch seconds into (year, month, day, hour, minute, second) in UTC
/// using Howard Hinnant's civil-from-days algorithm — zero forks, cross-platform.
fn unix_to_utc_parts(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32, hour, minute, second)
}

pub fn today_ymd() -> String {
    let (y, m, d, _, _, _) = unix_to_utc_parts(now_unix());
    format!("{:04}-{:02}-{:02}", y, m, d)
}

fn now_iso_local() -> String {
    let (y, m, d, hh, mm, ss) = unix_to_utc_parts(now_unix());
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}Z", y, m, d, hh, mm, ss)
}

fn audit_secret() -> &'static str {
    static SECRET: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SECRET.get_or_init(|| {
        let key_path = spavn_dir().join("audit.key");
        if let Ok(existing) = fs::read_to_string(&key_path) {
            let trimmed = existing.trim().to_string();
            if trimmed.len() >= 16 {
                return trimmed;
            }
        }
        let mut raw_bytes = [0u8; 24];
        let mut filled = false;
        if let Ok(mut urandom) = fs::File::open("/dev/urandom") {
            use std::io::Read;
            filled = urandom.read_exact(&mut raw_bytes).is_ok();
        }
        let generated = if filled {
            raw_bytes.iter().map(|b| format!("{:02x}", b)).collect()
        } else {
            format!("spavn-audit-{}-{}", now_unix(), std::process::id())
        };
        let _ = crate::config::write_atomic(&key_path, &format!("{}\n", generated));
        generated
    })
}

fn keyed_chain_hash_with(secret: &str, prev_hash: &str, payload: &str) -> String {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    for b in secret
        .bytes()
        .chain(prev_hash.bytes())
        .chain(payload.bytes())
    {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 = h2.wrapping_add((b as u64).wrapping_mul(0x9e3779b97f4a7c15));
        h2 = (h2 ^ (h2 >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    }
    format!("{:016x}{:016x}", h1, h2)
}

fn keyed_chain_hash(prev_hash: &str, payload: &str) -> String {
    keyed_chain_hash_with(audit_secret(), prev_hash, payload)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentRoleKey {
    Auto,
    Coder,
    Research,
    Reviewer,
    Security,
    Test,
    Docs,
    Refactor,
}

impl AgentRoleKey {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentRoleKey::Auto => "auto",
            AgentRoleKey::Coder => "coder",
            AgentRoleKey::Research => "research",
            AgentRoleKey::Reviewer => "reviewer",
            AgentRoleKey::Security => "security",
            AgentRoleKey::Test => "test",
            AgentRoleKey::Docs => "docs",
            AgentRoleKey::Refactor => "refactor",
        }
    }

    pub fn badge(&self) -> &'static str {
        match self {
            AgentRoleKey::Auto => "🎯 AUTO (Otomatik Rol)",
            AgentRoleKey::Coder => "💻 CODER (Uygulama)",
            AgentRoleKey::Research => "🔎 RESEARCH (Araştırma)",
            AgentRoleKey::Reviewer => "🔍 REVIEWER (Denetim)",
            AgentRoleKey::Security => "🛡️  SECURITY",
            AgentRoleKey::Test => "🧪 TEST",
            AgentRoleKey::Docs => "📖 DOCS",
            AgentRoleKey::Refactor => "🧹 REFACTOR (Mimari Temizlik)",
        }
    }

    pub fn parse_alias(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "auto" | "otomatik" => Some(Self::Auto),
            "coder" | "code" | "kod" => Some(Self::Coder),
            "research" | "arastir" | "araştır" | "arastirma" | "araştırma" | "investigate" => {
                Some(Self::Research)
            }
            "reviewer" | "review" | "incele" => Some(Self::Reviewer),
            "security" | "sec" | "güvenlik" => Some(Self::Security),
            "test" | "qa" => Some(Self::Test),
            "docs" | "doc" | "doküman" => Some(Self::Docs),
            "refactor" | "clean" => Some(Self::Refactor),
            _ => None,
        }
    }

    pub fn preamble(&self) -> &'static str {
        match self {
            AgentRoleKey::Auto | AgentRoleKey::Coder => {
                "[SPAVN ROLE: CODER] For code changes, implement cleanly with minimal blast radius adhering to existing code style. For research, system inspection, or questions, verify live facts using tools (web, bash, read, search) before answering."
            }
            AgentRoleKey::Research => {
                "[SPAVN ROLE: RESEARCH] Answer only from evidence you actually retrieved in this turn. For every factual claim give the source URL and, for anything that can change, its date. Prefer primary sources (official docs, release notes, source code, vendor changelogs) over blog summaries. If sources disagree, state both and say which you trust and why. Never present a guess, an assumed API signature or a remembered version number as fact — if retrieval failed or is silent, say `bulunamadı` / `not found` and name what you tried."
            }
            AgentRoleKey::Reviewer => {
                "[SPAVN ROLE: REVIEWER] Find concrete bugs, edge cases, race conditions, and regressions. Cite exact file:line locations and provide surgical fixes. Zero fluff."
            }
            AgentRoleKey::Security => {
                "[SPAVN ROLE: SECURITY] Focus on injection, auth bypass, secret exposure, unsafe input handling, and privilege escalation. Explain and fix every finding."
            }
            AgentRoleKey::Test => {
                "[SPAVN ROLE: TEST] Write deterministic, fast verification tests covering happy paths, boundary conditions, and error paths."
            }
            AgentRoleKey::Docs => {
                "[SPAVN ROLE: DOCS] Write concise, verifiable technical documentation grounded strictly in actual source files."
            }
            AgentRoleKey::Refactor => {
                "[SPAVN ROLE: REFACTOR] Improve structure, eliminate duplication, and delete dead code WITHOUT changing external behavior. Verify compilation after every step."
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentPhase {
    Plan,
    Code,
}

impl AgentPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentPhase::Plan => "plan",
            AgentPhase::Code => "code",
        }
    }

    pub fn badge(&self) -> &'static str {
        match self {
            AgentPhase::Plan => "📐 PLAN",
            AgentPhase::Code => "💻 CODE (Uygulama)",
        }
    }

    pub fn short_badge(&self) -> &'static str {
        match self {
            AgentPhase::Plan => "📐 PLAN",
            AgentPhase::Code => "💻 CODE",
        }
    }

    pub fn parse_alias(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "plan" | "tasarim" | "tasarım" | "design" => Some(Self::Plan),
            "code" | "kod" | "act" | "apply" | "uygula" => Some(Self::Code),
            _ => None,
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            AgentPhase::Plan => AgentPhase::Code,
            AgentPhase::Code => AgentPhase::Plan,
        }
    }

    pub fn preamble(&self) -> Option<&'static str> {
        match self {
            AgentPhase::Plan => Some(
                "[SPAVN PHASE: PLAN] READ-ONLY phase: the write, edit and bash tools are hard-locked; you may use read, search, web, memory and skill only. Your deliverable is a concrete plan: target files, ordered steps, risks, and a verification/test strategy. When the plan is complete, stop and wait — the user unlocks changes with /code or \\. Do not attempt writes.",
            ),
            AgentPhase::Code => None,
        }
    }
}

/// True when `kw` starts a word in `text`. Suffixes stay allowed (Turkish "incelesene",
/// "testleri"), but a keyword inside another word ("latest", "Authenticate") does not count.
fn starts_a_word(text: &str, kw: &str) -> bool {
    text.match_indices(kw).any(|(i, _)| {
        text[..i]
            .chars()
            .next_back()
            .map_or(true, |c| !c.is_alphanumeric())
    })
}

/// Keyword router that returns `None` when no engineering role keyword matched (general chat,
/// product research, bare URLs), so callers avoid injecting `[SPAVN ROLE: CODER]` into non-coding turns.
pub fn dispatch_optional_role_from_prompt(prompt: &str) -> Option<AgentRoleKey> {
    // URLs carry file names and query strings (`Test%20Bulgular.xlsx`), not intent.
    // Normalize Turkish dotted capital 'İ' (which Rust lowers to "i\u{307}") before keyword matching.
    let lower = prompt
        .replace('İ', "i")
        .to_lowercase()
        .replace('\u{307}', "")
        .split_whitespace()
        .filter(|w| !w.contains("://") && !w.starts_with("www."))
        .collect::<Vec<_>>()
        .join(" ");
    // Security and Reviewer take priority over Coder on 1-1 ties (e.g. "fix security bug"),
    // while Coder precedes Test/Docs/Refactor so combined "fix and add test" routes to Coder.
    let rules: &[(AgentRoleKey, &[&str])] = &[
        (
            AgentRoleKey::Security,
            &[
                "security",
                "vulnerab",
                "secret",
                "cve",
                "xss",
                "sqli",
                "owasp",
                "injection",
                "csrf",
                "auth",
            ],
        ),
        (AgentRoleKey::Reviewer, &["review", "audit"]),
        (
            AgentRoleKey::Coder,
            &["implement", "fix", "patch", "build", "bug"],
        ),
        (
            AgentRoleKey::Research,
            &[
                "research",
                "araştır",
                "arastir",
                "investigate",
                "derinlemesine",
                "kaynakl",
            ],
        ),
        (
            AgentRoleKey::Test,
            &[
                "test", "spec", "coverage", "vitest", "jest", "pytest", "ctest", "unit", "e2e",
            ],
        ),
        (
            AgentRoleKey::Docs,
            &["readme", "document", "jsdoc", "comment", "wiki", "docs"],
        ),
        (
            AgentRoleKey::Refactor,
            &["refactor", "cleanup", "rename", "dedup"],
        ),
    ];

    let mut best: Option<AgentRoleKey> = None;
    let mut best_score = 0usize;
    for (role, kws) in rules {
        let score = kws.iter().filter(|kw| starts_a_word(&lower, kw)).count();
        if score > best_score {
            best_score = score;
            best = Some(*role);
        }
    }
    best
}

/// Applies active phase and role preamble prefixes to a user prompt consistently across CLI and Bridge.
pub fn decorate_user_prompt(
    expanded: String,
    active_role: AgentRoleKey,
    raw_prompt: &str,
    phase: AgentPhase,
) -> (String, Option<AgentRoleKey>) {
    let optional_role = if active_role == AgentRoleKey::Auto {
        dispatch_optional_role_from_prompt(raw_prompt)
    } else {
        Some(active_role)
    };
    let out = if phase == AgentPhase::Plan {
        if let Some(phase_preamble) = phase.preamble() {
            if let Some(r) = optional_role.filter(|r| {
                matches!(
                    r,
                    AgentRoleKey::Reviewer
                        | AgentRoleKey::Security
                        | AgentRoleKey::Docs
                        | AgentRoleKey::Research
                )
            }) {
                format!("{}\n{}\n\n{}", phase_preamble, r.preamble(), expanded)
            } else {
                format!("{}\n\n{}", phase_preamble, expanded)
            }
        } else {
            expanded
        }
    } else if let Some(r) = optional_role {
        format!("{}\n\n{}", r.preamble(), expanded)
    } else {
        expanded
    };
    (out, optional_role)
}

pub fn dispatch_role_from_prompt(prompt: &str) -> AgentRoleKey {
    dispatch_optional_role_from_prompt(prompt).unwrap_or(AgentRoleKey::Coder)
}

pub fn detect_secrets_in_text(text: &str) -> Vec<&'static str> {
    let mut found = Vec::new();
    if text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----") {
        found.push("private-key");
    }
    for token in text
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | '='))
    {
        if token.len() == 20
            && token.starts_with("AKIA")
            && token
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && !found.contains(&"aws-access-key")
        {
            found.push("aws-access-key");
        }
        if token.len() >= 38
            && (token.starts_with("ghp_")
                || token.starts_with("gho_")
                || token.starts_with("ghu_")
                || token.starts_with("ghs_")
                || token.starts_with("ghr_"))
            && !found.contains(&"github-token")
        {
            found.push("github-token");
        }
        if token.len() >= 28 && token.starts_with("sk_live_") && !found.contains(&"stripe-live-key")
        {
            found.push("stripe-live-key");
        }
        if token.len() >= 15
            && (token.starts_with("xoxb-")
                || token.starts_with("xoxa-")
                || token.starts_with("xoxp-")
                || token.starts_with("xoxr-"))
            && !found.contains(&"slack-token")
        {
            found.push("slack-token");
        }
        if token.len() == 39 && token.starts_with("AIza") && !found.contains(&"google-api-key") {
            found.push("google-api-key");
        }
    }
    found
}

pub fn scrub_secrets(text: &str) -> String {
    let mut out = text.to_string();
    while let Some(start) = out.find("-----BEGIN ") {
        if let Some(priv_pos) = out[start..].find("PRIVATE KEY-----") {
            if let Some(end_rel) = out[start + priv_pos..].find("-----END ") {
                if let Some(end_tail) = out[start + priv_pos + end_rel + 9..].find("-----") {
                    let full_end = start + priv_pos + end_rel + 9 + end_tail + 5;
                    out.replace_range(start..full_end, "[REDACTED:private-key]");
                    continue;
                }
            }
        }
        break;
    }
    let prefixes: &[(&str, &str)] = &[
        ("AKIA", "[REDACTED:aws-key]"),
        ("ghp_", "[REDACTED:github-token]"),
        ("gho_", "[REDACTED:github-token]"),
        ("ghs_", "[REDACTED:github-token]"),
        ("sk_live_", "[REDACTED:stripe-key]"),
        ("xoxb-", "[REDACTED:slack-token]"),
        ("xoxp-", "[REDACTED:slack-token]"),
        ("AIza", "[REDACTED:google-key]"),
    ];
    for (pref, replacement) in prefixes {
        let mut search_from = 0usize;
        while let Some(rel) = out[search_from..].find(pref) {
            let idx = search_from + rel;
            let end = out[idx..]
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
                .map(|e| idx + e)
                .unwrap_or(out.len());
            let tok_len = end - idx;
            if tok_len >= 16 {
                out.replace_range(idx..end, replacement);
                search_from = idx + replacement.len();
            } else {
                search_from = end;
            }
        }
    }
    out
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AuditActionRecord {
    pub ts: String,
    pub kind: String,
    pub model: String,
    pub host: String,
    pub path: String,
    pub additions: usize,
    pub deletions: usize,
    pub prompt_preview: String,
    pub prev_hash: String,
    pub hash: String,
}

/// Serializes read-prev-hash → append inside one process. Without it two threads (parallel
/// subagents, or the test harness) read the same `prev_hash` and their `writeln!` calls
/// interleaved, gluing two JSON objects onto one line and breaking the chain.
static AUDIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Parses every record of one audit day file, including lines where an older build glued two
/// objects together (`{…}{…}`): those used to be dropped silently, which broke the hash chain.
fn parse_audit_lines(content: &str) -> Vec<AuditActionRecord> {
    let mut out = Vec::new();
    for line in content.lines() {
        let stream = serde_json::Deserializer::from_str(line).into_iter::<AuditActionRecord>();
        for rec in stream {
            match rec {
                Ok(r) => out.push(r),
                Err(_) => break,
            }
        }
    }
    out
}

/// Shell commands that change state outside the `edit`/`write` tools (config edits over ssh,
/// `rm`, redirections, package installs). Only these are audited, so read-only probes such as
/// `grep`, `cat` or `cargo test` never flood the trail.
pub fn shell_command_mutates(command: &str) -> bool {
    let low = command.to_ascii_lowercase();
    // Command words: must start a word (`git add ` must not match `dd `, `platform ` not `rm `).
    const WORDS: &[&str] = &[
        "sed -i",
        "perl -pi",
        "tee ",
        "rm ",
        "mv ",
        "cp ",
        "chmod ",
        "chown ",
        "ln -s",
        "mkdir ",
        "truncate ",
        "dd ",
        "git commit",
        "git push",
        "git reset",
        "git checkout ",
        "git restore",
        "git tag",
        "brew install",
        "brew uninstall",
        "pip install",
        "pip3 install",
        "npm install",
        "cargo install",
        "launchctl ",
        "systemctl ",
        "kill ",
        "pkill ",
        "hf download",
        "huggingface-cli download",
        "curl -o",
        "wget ",
        "rsync ",
        "scp ",
    ];
    // In-script writes (python/node heredocs over ssh rewriting a config).
    const RAW: &[&str] = &[
        ".write(",
        "write_text(",
        ".write_bytes(",
        "writefilesync(",
        "'w')",
        "\"w\")",
        "'a')",
        "\"a\")",
        "os.remove(",
        "shutil.",
        "unlink(",
    ];
    let word_hit = |w: &str| {
        low.match_indices(w).any(|(i, _)| {
            i == 0
                || matches!(
                    low.as_bytes()[i - 1],
                    b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'(' | b'\'' | b'"' | b'`'
                )
        })
    };
    if WORDS.iter().any(|w| word_hit(w)) || RAW.iter().any(|m| low.contains(m)) {
        return true;
    }
    // Output redirection to a file (`> x`, `>> x`, `1> x`) — not `2>&1`, `>/dev/null`, `->`,
    // `=>`, tags (`<b>`) or comparisons against a number (`x > 3`).
    let bytes = low.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'>' {
            continue;
        }
        let prev = if i > 0 { bytes[i - 1] } else { b' ' };
        if !(prev.is_ascii_whitespace() || prev == b'1' || prev == b'>') {
            continue;
        }
        if prev == b'>' && i >= 2 && !(bytes[i - 2].is_ascii_whitespace() || bytes[i - 2] == b'1') {
            continue;
        }
        let rest = low[i + 1..].trim_start_matches('>').trim_start();
        if rest.is_empty()
            || rest.starts_with('&')
            || rest.starts_with("/dev/null")
            || rest.starts_with(|c: char| c.is_ascii_digit() || c == '=')
        {
            continue;
        }
        return true;
    }
    false
}

// Test-only opt-in for `record_audit_action`; see the comment inside it.
#[cfg(test)]
thread_local! {
    pub(crate) static AUDIT_CAPTURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn record_audit_action(
    kind: &str,
    model: &str,
    host: &str,
    path: &str,
    additions: usize,
    deletions: usize,
    prompt_preview: &str,
) {
    // Unit tests exercise the edit tools against temp files; without an isolated `SPAVN_HOME`
    // they used to append hundreds of `model:"default"` records to the user's real trail.
    if cfg!(test) && std::env::var_os("SPAVN_HOME").is_none() {
        return;
    }
    // `SPAVN_HOME` is process-global: while one test points it at its own temp root, edit/shell
    // tests running on other threads would append their records to that root and break its count.
    // In tests only threads that opted in write the trail.
    #[cfg(test)]
    if !AUDIT_CAPTURE.with(|c| c.get()) {
        return;
    }
    let _guard = AUDIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = spavn_dir().join("audit");
    let _ = fs::create_dir_all(&dir);
    // The record embeds a prompt preview, so the directory and the day file are owner-only:
    // inheriting the umask would leave them group/world readable on a permissive setup.
    crate::config::set_owner_only_mode(&dir, 0o700);
    let file_path = dir.join(format!("{}.jsonl", today_ymd()));

    let prev_hash = fs::read_to_string(&file_path)
        .ok()
        .and_then(|c| parse_audit_lines(&c).pop())
        .map(|r| r.hash)
        .unwrap_or_default();

    let ts = now_iso_local();
    let clean_prompt: String = scrub_secrets(prompt_preview)
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(90)
        .collect();

    let payload = format!(
        "{}|{}|{}|{}|{}|{}|{}|{}",
        ts, kind, model, host, path, additions, deletions, clean_prompt
    );
    let hash = keyed_chain_hash(&prev_hash, &payload);

    let rec = AuditActionRecord {
        ts,
        kind: kind.to_string(),
        model: model.to_string(),
        host: host.to_string(),
        path: path.to_string(),
        additions,
        deletions,
        prompt_preview: clean_prompt,
        prev_hash,
        hash,
    };

    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file_path)
    {
        crate::config::set_owner_only_mode(&file_path, 0o600);
        if let Ok(mut json_line) = serde_json::to_string(&rec) {
            // One `write_all` of the whole line: an O_APPEND write this small lands atomically,
            // so a second process can never splice its record between the object and `\n`.
            json_line.push('\n');
            let _ = file.write_all(json_line.as_bytes());
        }
    }
}

pub fn load_audit_records(
    limit: usize,
    file_filter: Option<&str>,
) -> (Vec<AuditActionRecord>, bool) {
    let dir = spavn_dir().join("audit");
    let Ok(rd) = fs::read_dir(&dir) else {
        return (Vec::new(), true);
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    files.sort();

    let mut all_records = Vec::new();
    let mut chain_valid = true;

    for fpath in files {
        let Ok(file) = fs::File::open(&fpath) else {
            continue;
        };
        let mut content = String::new();
        let mut reader = BufReader::new(file);
        if std::io::Read::read_to_string(&mut reader, &mut content).is_err() {
            continue;
        }
        let mut prev_hash = String::new();
        for rec in parse_audit_lines(&content) {
            {
                let payload = format!(
                    "{}|{}|{}|{}|{}|{}|{}|{}",
                    rec.ts,
                    rec.kind,
                    rec.model,
                    rec.host,
                    rec.path,
                    rec.additions,
                    rec.deletions,
                    rec.prompt_preview
                );
                let expected = keyed_chain_hash(&prev_hash, &payload);
                let legacy_expected =
                    keyed_chain_hash_with("spavn-audit-chain-v0.1", &prev_hash, &payload);
                if rec.prev_hash != prev_hash
                    || (rec.hash != expected && rec.hash != legacy_expected)
                {
                    chain_valid = false;
                }
                prev_hash = rec.hash.clone();
                if let Some(flt) = file_filter {
                    if !rec.path.contains(flt) {
                        continue;
                    }
                }
                all_records.push(rec);
            }
        }
    }

    let len = all_records.len();
    let tail = if len > limit {
        all_records.into_iter().skip(len - limit).collect()
    } else {
        all_records
    };
    (tail, chain_valid)
}

pub fn render_audit_panel(file_filter: Option<&str>) {
    let (records, valid) = load_audit_records(15, file_filter);
    let chain_badge = if valid {
        format!("{}🟢 CHAIN VERIFIED (HMAC-FNV128){}", GREEN, RESET)
    } else {
        format!("{}🔴 CHAIN BROKEN{}", RED, RESET)
    };
    let title = match file_filter {
        Some(f) => format!("🔍 SPAVN BLAME / FILE TRACE ({})", f),
        None => "⛓️  SPAVN AI ACTION AUDIT TRAIL".to_string(),
    };

    println!(
        "\n{}╭─ {} · {} ─────────────────────{}",
        CYAN, title, chain_badge, RESET
    );
    if records.is_empty() {
        println!(
            "{}│{} {}No tracked action trace found yet.{}",
            CYAN, RESET, DIM, RESET
        );
    } else {
        for r in records {
            let short_hash: String = r.hash.chars().take(8).collect();
            println!(
                "{}│{} {}[{}]{} {} · 🧠 {}{}{} · 📄 {}{}{} ({}+{}{}/{}-{}{})",
                CYAN,
                RESET,
                DIM,
                short_hash,
                RESET,
                r.ts,
                GREEN,
                r.model,
                RESET,
                BOLD,
                r.path,
                RESET,
                GREEN,
                r.additions,
                RESET,
                RED,
                r.deletions,
                RESET
            );
            if !r.prompt_preview.is_empty() {
                println!(
                    "{}│{}    └─ 💬 Prompt: {}\"{}\"{}",
                    CYAN, RESET, DIM, r.prompt_preview, RESET
                );
            }
        }
    }
    println!(
        "{}╰────────────────────────────────────────────────────────────────────────────{}",
        CYAN, RESET
    );
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ContextPin {
    pub id: usize,
    pub project: String,
    pub content: String,
    pub created_at: String,
}

fn pins_file(cwd: &str) -> PathBuf {
    let dir = spavn_dir().join("pins");
    let _ = fs::create_dir_all(&dir);
    dir.join(format!("{}.json", project_slug(cwd)))
}

pub fn load_pins(cwd: &str) -> Vec<ContextPin> {
    let Ok(raw) = fs::read_to_string(pins_file(cwd)) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<ContextPin>>(&raw).unwrap_or_default()
}

pub fn add_pin(cwd: &str, text: &str) -> ContextPin {
    let mut pins = load_pins(cwd);
    let next_id = pins.iter().map(|p| p.id).max().unwrap_or(0) + 1;
    let pin = ContextPin {
        id: next_id,
        project: project_slug(cwd),
        content: text.trim().to_string(),
        created_at: now_iso_local(),
    };
    pins.push(pin.clone());
    if let Ok(s) = serde_json::to_string_pretty(&pins) {
        let _ = fs::write(pins_file(cwd), s);
    }
    pin
}

/// Updates the text of an existing project pin. Returns false when the id does not exist.
pub fn update_pin(cwd: &str, id: usize, text: &str) -> bool {
    let mut pins = load_pins(cwd);
    let Some(pin) = pins.iter_mut().find(|p| p.id == id) else {
        return false;
    };
    pin.content = text.trim().to_string();
    if let Ok(s) = serde_json::to_string_pretty(&pins) {
        let _ = fs::write(pins_file(cwd), s);
        true
    } else {
        false
    }
}

pub fn remove_pin(cwd: &str, id: usize) -> bool {
    let mut pins = load_pins(cwd);
    let before = pins.len();
    pins.retain(|p| p.id != id);
    if pins.len() != before {
        if let Ok(s) = serde_json::to_string_pretty(&pins) {
            let _ = fs::write(pins_file(cwd), s);
        }
        return true;
    }
    false
}

pub fn render_pins_panel(cwd: &str) {
    let pins = load_pins(cwd);
    println!(
        "\n{}╭─ 📌 SPAVN PINNED PROJECT CONTEXT (PINS — {}) ─────────────────────{}",
        CYAN,
        project_slug(cwd),
        RESET
    );
    if pins.is_empty() {
        println!(
            "{}│{} {}No pinned rule/note. To add: /pin <rule or architecture decision>{}",
            CYAN, RESET, DIM, RESET
        );
    } else {
        for p in pins {
            println!(
                "{}│{} {}#{:<2}{} {} {}({}){}",
                CYAN, RESET, YELLOW, p.id, RESET, p.content, DIM, p.created_at, RESET
            );
        }
        println!("{}│{} {}To delete: /unpin <id>{}", CYAN, RESET, DIM, RESET);
    }
    println!(
        "{}╰────────────────────────────────────────────────────────────────────────────{}",
        CYAN, RESET
    );
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct KnowledgeArtifact {
    pub ts: String,
    pub project: String,
    pub files: Vec<String>,
    pub summary: String,
}

pub fn record_knowledge_artifact(cwd: &str, files: &[String], summary: &str) {
    if files.is_empty() || summary.trim().is_empty() {
        return;
    }
    let dir = spavn_dir().join("artifacts");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join(format!("{}.jsonl", project_slug(cwd)));
    let item = KnowledgeArtifact {
        ts: now_iso_local(),
        project: project_slug(cwd),
        files: files.to_vec(),
        summary: summary.trim().chars().take(220).collect(),
    };
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        if let Ok(line) = serde_json::to_string(&item) {
            let _ = writeln!(f, "{}", line);
        }
    }
}

fn is_artifact_stopword(w: &str) -> bool {
    matches!(
        w,
        "bir"
            | "bu"
            | "şu"
            | "ve"
            | "ile"
            | "için"
            | "gibi"
            | "daha"
            | "çok"
            | "az"
            | "var"
            | "yok"
            | "varmı"
            | "mı"
            | "mi"
            | "mu"
            | "mü"
            | "ne"
            | "nasıl"
            | "neden"
            | "ama"
            | "fakat"
            | "veya"
            | "ya"
            | "da"
            | "de"
            | "ki"
            | "ben"
            | "sen"
            | "biz"
            | "siz"
            | "sence"
            | "bence"
            | "baksana"
            | "bak"
            | "yap"
            | "yapalım"
            | "yapabilir"
            | "olur"
            | "oldu"
            | "olsun"
            | "şuan"
            | "şimdi"
            | "artık"
            | "başka"
            | "eksik"
            | "sorun"
            | "hata"
            | "tamam"
            | "evet"
            | "hayır"
            | "the"
            | "and"
            | "for"
            | "with"
            | "this"
            | "that"
            | "from"
            | "are"
            | "was"
            | "were"
            | "have"
            | "has"
            | "had"
            | "not"
            | "but"
            | "you"
            | "can"
            | "all"
            | "any"
            | "our"
            | "out"
            | "now"
            | "yes"
            | "please"
            | "thanks"
            | "bul"
            | "bana"
            | "lazım"
            | "olmasın"
            | "kesinlikle"
            | "ozaman"
            | "zaman"
            | "peki"
            | "kardeş"
            | "son"
            | "sonra"
            | "önce"
            | "den"
            | "dan"
            | "mesela"
            | "tekrar"
            | "sanırım"
            | "bunda"
            | "bunu"
            | "bunun"
            | "bunlar"
            | "güncelleme"
            | "bakalım"
            | "canlı"
            | "canlıya"
            | "olabilir"
            | "acaba"
            | "diğer"
            | "bizde"
            | "sadece"
            | "hala"
            | "yine"
            | "kadar"
            | "olan"
            | "göre"
            | "üzerinden"
            | "find"
            | "give"
            | "need"
            | "want"
            | "continue"
            | "after"
            | "before"
            | "again"
            | "still"
            | "just"
            | "about"
            | "then"
            | "also"
            | "only"
    )
}

fn strip_urls(s: &str) -> String {
    s.split_whitespace()
        .filter(|tok| {
            let lower = tok.to_ascii_lowercase();
            !lower.starts_with("http://") && !lower.starts_with("https://")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn tokenize_artifact_text(s: &str) -> Vec<String> {
    let mut out: Vec<String> = s
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '.')
        .map(|w| w.trim_matches('.'))
        .filter(|w| w.chars().count() >= 3)
        .map(|w| w.to_string())
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn extract_artifact_query_terms(query: &str) -> Vec<String> {
    let cleaned = strip_urls(query);
    if cleaned.trim().chars().count() < 16 {
        return Vec::new();
    }
    let mut terms: Vec<String> = tokenize_artifact_text(&cleaned)
        .into_iter()
        .filter(|s| !is_artifact_stopword(s))
        .collect();
    terms.sort();
    terms.dedup();
    terms
}

fn is_generic_path_segment(term: &str) -> bool {
    matches!(
        term,
        "users"
            | "home"
            | "apps"
            | "src"
            | "lib"
            | "bin"
            | "backend"
            | "frontend"
            | "test"
            | "tests"
            | "docs"
            | "config"
            | "index"
            | "main"
            | "mod"
            | "utils"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
            | "txt"
            | "md"
    )
}

fn is_specific_file_term(term: &str) -> bool {
    !is_generic_path_segment(term)
        && (term.chars().count() >= 4
            || term.contains('.')
            || term.contains('_')
            || term.contains('-'))
}

fn artifact_has_file_in_cwd(cwd: &str, art: &KnowledgeArtifact) -> bool {
    if art.files.is_empty() {
        return false;
    }
    let cwd_norm = cwd.trim_end_matches('/');
    if cwd_norm.is_empty() {
        return true;
    }
    art.files.iter().any(|f| {
        let p = Path::new(f);
        !p.is_absolute() || f == cwd_norm || f.starts_with(&format!("{}/", cwd_norm))
    })
}

fn score_artifact_match_parts(
    q_terms: &[String],
    art: &KnowledgeArtifact,
) -> Option<(usize, usize)> {
    if q_terms.is_empty() {
        return None;
    }
    let file_tokens = tokenize_artifact_text(&art.files.join(" "));
    let summary_tokens = tokenize_artifact_text(&art.summary);
    let file_hits = q_terms
        .iter()
        .filter(|t| is_specific_file_term(t) && file_tokens.iter().any(|ft| ft == *t))
        .count();
    let summary_hits = q_terms
        .iter()
        .filter(|t| summary_tokens.iter().any(|st| st == *t))
        .count();
    // Require at least one concrete file/symbol token match (`file_hits >= 1`) so
    // conversational follow-ups like "sıradan devam edelim" never pull unrelated past
    // artifacts just because an old summary happened to contain the same phrasing.
    if file_hits >= 1 {
        Some((file_hits * 2 + summary_hits, file_hits))
    } else {
        None
    }
}

#[cfg(test)]
fn score_artifact_match(q_terms: &[String], art: &KnowledgeArtifact) -> Option<usize> {
    score_artifact_match_parts(q_terms, art).map(|(score, _)| score)
}

pub fn retrieve_relevant_artifacts(cwd: &str, query: &str, k: usize) -> Vec<KnowledgeArtifact> {
    let q_terms = extract_artifact_query_terms(query);
    if q_terms.is_empty() {
        return Vec::new();
    }
    let path = spavn_dir()
        .join("artifacts")
        .join(format!("{}.jsonl", project_slug(cwd)));
    let Ok(f) = fs::File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(f);
    let items: Vec<KnowledgeArtifact> = reader
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<KnowledgeArtifact>(&l).ok())
        .collect();

    let mut scored: Vec<(usize, KnowledgeArtifact)> = items
        .into_iter()
        .filter_map(|art| {
            let (score, file_hits) = score_artifact_match_parts(&q_terms, &art)?;
            // Never leak out-of-workspace artifacts (e.g. ~/.spavn/config.json) into a project
            // prompt unless the user explicitly named a file token from that artifact.
            if file_hits == 0 && !artifact_has_file_in_cwd(cwd, &art) {
                return None;
            }
            Some((score, art))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().take(k).map(|(_, a)| a).collect()
}

pub struct GateOutcome {
    pub name: String,
    pub command: String,
    pub passed: bool,
    pub duration_ms: u128,
    pub output_preview: String,
}

pub fn detect_project_gates(cwd: &str) -> Vec<(String, String)> {
    let root = Path::new(cwd);
    let mut gates = Vec::new();
    if root.join("Cargo.toml").exists() {
        gates.push(("rust-check".to_string(), "cargo check --quiet".to_string()));
    }
    if root.join("tsconfig.json").exists() {
        gates.push(("ts-types".to_string(), "npx tsc --noEmit".to_string()));
    }
    if root.join("package.json").exists() {
        if let Ok(pkg) = fs::read_to_string(root.join("package.json")) {
            if pkg.contains("\"lint\"") {
                gates.push(("npm-lint".to_string(), "npm run lint --silent".to_string()));
            }
            if pkg.contains("\"test\"") {
                gates.push(("npm-test".to_string(), "npm test --silent".to_string()));
            }
        }
    }
    if root.join("pyproject.toml").exists() || root.join("pytest.ini").exists() {
        gates.push(("pytest".to_string(), "pytest -q".to_string()));
    }
    if root.join("go.work").exists() {
        if let Ok(content) = fs::read_to_string(root.join("go.work")) {
            let modules = crate::tools::edit::parse_go_work_modules(&content);
            for m in modules {
                let m_clean = m.trim_start_matches("./");
                gates.push((
                    format!("go-vet-{}", m_clean),
                    format!("cd {} && go vet ./...", m),
                ));
            }
        }
    } else if root.join("go.mod").exists() {
        gates.push(("go-vet".to_string(), "go vet ./...".to_string()));
    }
    gates
}

pub fn run_janitor_gates(cwd: &str) -> Vec<GateOutcome> {
    let gates = detect_project_gates(cwd);
    let mut outcomes = Vec::new();
    for (name, cmd) in gates {
        let start = std::time::Instant::now();
        let out = Command::new(crate::config::shell_bin())
            .arg("-c")
            .arg(&cmd)
            .current_dir(cwd)
            .output();
        let ms = start.elapsed().as_millis();
        match out {
            Ok(o) => {
                let passed = o.status.success();
                let combined = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                let preview: String = combined
                    .lines()
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                    .take(3)
                    .collect::<Vec<_>>()
                    .join(" | ")
                    .chars()
                    .take(120)
                    .collect();
                outcomes.push(GateOutcome {
                    name,
                    command: cmd,
                    passed,
                    duration_ms: ms,
                    output_preview: preview,
                });
                if !passed {
                    break;
                }
            }
            Err(e) => {
                outcomes.push(GateOutcome {
                    name,
                    command: cmd,
                    passed: false,
                    duration_ms: ms,
                    output_preview: e.to_string(),
                });
                break;
            }
        }
    }
    outcomes
}

pub fn render_janitor_panel(cwd: &str) {
    let outcomes = run_janitor_gates(cwd);
    println!(
        "\n{}╭─ 🧹 SPAVN JANITOR QUALITY GATES ({}) ──────────────────────────────{}",
        CYAN,
        project_slug(cwd),
        RESET
    );
    if outcomes.is_empty() {
        println!(
            "{}│{} {}No auto-detected quality gate in this directory (Cargo.toml / tsconfig / package.json).{}",
            CYAN, RESET, DIM, RESET
        );
    } else {
        for g in outcomes {
            let badge = if g.passed {
                format!("{}🟢 PASS ({:>4}ms){}", GREEN, g.duration_ms, RESET)
            } else {
                format!("{}🔴 FAIL ({:>4}ms){}", RED, g.duration_ms, RESET)
            };
            println!(
                "{}│{} {:<14} │ {} │ {}{}{}",
                CYAN, RESET, g.name, badge, DIM, g.command, RESET
            );
            if !g.output_preview.is_empty() {
                println!(
                    "{}│{}    └─ {}{}{}",
                    CYAN, RESET, YELLOW, g.output_preview, RESET
                );
            }
        }
    }
    println!(
        "{}╰────────────────────────────────────────────────────────────────────────────{}",
        CYAN, RESET
    );
}

pub fn render_repo_wiki(cwd: &str) {
    let root = Path::new(cwd);
    let ignored = [
        ".git",
        "node_modules",
        "target",
        "dist",
        "build",
        "out",
        "out-build",
        ".next",
        "vendor",
    ];
    let mut ext_counts: HashMap<String, usize> = HashMap::new();
    let mut modules: HashMap<String, Vec<String>> = HashMap::new();
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;

    #[allow(clippy::too_many_arguments)]
    fn walk_wiki(
        dir: &Path,
        root: &Path,
        ignored: &[&str],
        depth: usize,
        ext_counts: &mut HashMap<String, usize>,
        modules: &mut HashMap<String, Vec<String>>,
        total_files: &mut usize,
        total_bytes: &mut u64,
    ) {
        if depth > 3 || *total_files >= 2000 {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || ignored.contains(&name.as_str()) {
                continue;
            }
            let p = entry.path();
            if p.is_dir() {
                walk_wiki(
                    &p,
                    root,
                    ignored,
                    depth + 1,
                    ext_counts,
                    modules,
                    total_files,
                    total_bytes,
                );
            } else if p.is_file() {
                let rel = p
                    .strip_prefix(root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .to_string();
                let ext = p
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("other")
                    .to_lowercase();
                *ext_counts.entry(ext).or_insert(0) += 1;
                *total_files += 1;
                if let Ok(m) = entry.metadata() {
                    *total_bytes += m.len();
                }
                let top_mod = rel.split('/').next().unwrap_or("root").to_string();
                let entry_list = modules.entry(top_mod).or_default();
                if entry_list.len() < 6 {
                    entry_list.push(rel);
                }
            }
        }
    }

    walk_wiki(
        root,
        root,
        &ignored,
        0,
        &mut ext_counts,
        &mut modules,
        &mut total_files,
        &mut total_bytes,
    );

    let mut top_exts: Vec<(String, usize)> = ext_counts.into_iter().collect();
    top_exts.sort_by_key(|a| std::cmp::Reverse(a.1));
    let langs: String = top_exts
        .into_iter()
        .take(6)
        .map(|(e, c)| format!("{} ({})", e, c))
        .collect::<Vec<_>>()
        .join(", ");

    println!(
        "\n{}╭─ 📖 SPAVN REPO WIKI — {} ({} dosya, {} KB) ───────────────────{}",
        CYAN,
        project_slug(cwd),
        total_files,
        total_bytes / 1024,
        RESET
    );
    println!(
        "{}│{} {}Language / File Distribution:{} {}",
        CYAN, RESET, BOLD, RESET, langs
    );
    let mut mod_keys: Vec<_> = modules.keys().cloned().collect();
    mod_keys.sort();
    for k in mod_keys.into_iter().take(10) {
        if let Some(files) = modules.get(&k) {
            println!(
                "{}│{}  ├─ {}📁 {:<16}{} → {}{}{}",
                CYAN,
                RESET,
                GREEN,
                k,
                RESET,
                DIM,
                files.join(", "),
                RESET
            );
        }
    }
    println!(
        "{}╰────────────────────────────────────────────────────────────────────────────{}",
        CYAN, RESET
    );
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SpavnGoal {
    pub id: usize,
    pub project: String,
    pub objective: String,
    pub state: String,
    pub created_at: String,
}

fn goals_file() -> PathBuf {
    spavn_dir().join("goals.json")
}

pub fn load_goals(cwd: &str) -> Vec<SpavnGoal> {
    let Ok(raw) = fs::read_to_string(goals_file()) else {
        return Vec::new();
    };
    let all: Vec<SpavnGoal> = serde_json::from_str(&raw).unwrap_or_default();
    let slug = project_slug(cwd);
    all.into_iter().filter(|g| g.project == slug).collect()
}

pub fn add_goal(cwd: &str, objective: &str) -> SpavnGoal {
    let mut all: Vec<SpavnGoal> = fs::read_to_string(goals_file())
        .ok()
        .and_then(|r| serde_json::from_str(&r).ok())
        .unwrap_or_default();
    let next_id = all.iter().map(|g| g.id).max().unwrap_or(0) + 1;
    let g = SpavnGoal {
        id: next_id,
        project: project_slug(cwd),
        objective: objective.trim().to_string(),
        state: "active".to_string(),
        created_at: now_iso_local(),
    };
    all.push(g.clone());
    if let Ok(s) = serde_json::to_string_pretty(&all) {
        let _ = fs::write(goals_file(), s);
    }
    g
}

pub fn complete_goal(id: usize) -> bool {
    let mut all: Vec<SpavnGoal> = fs::read_to_string(goals_file())
        .ok()
        .and_then(|r| serde_json::from_str(&r).ok())
        .unwrap_or_default();
    let mut found = false;
    for g in &mut all {
        if g.id == id {
            g.state = "done".to_string();
            found = true;
        }
    }
    if found {
        if let Ok(s) = serde_json::to_string_pretty(&all) {
            let _ = fs::write(goals_file(), s);
        }
    }
    found
}

pub fn render_goals_panel(cwd: &str) {
    let goals = load_goals(cwd);
    println!(
        "\n{}╭─ 🎯 SPAVN PROJECT GOALS (GOALS — {}) ─────────────────────────────{}",
        CYAN,
        project_slug(cwd),
        RESET
    );
    if goals.is_empty() {
        println!(
            "{}│{} {}No active goals. To add: /goal <goal description> · To complete: /goal done <id>{}",
            CYAN, RESET, DIM, RESET
        );
    } else {
        for g in goals {
            let badge = if g.state == "done" {
                format!("{}✅ DONE{}", GREEN, RESET)
            } else {
                format!("{}🎯 ACTIVE{}", YELLOW, RESET)
            };
            println!(
                "{}│{} #{:<2} │ {} │ {} {}({}){}",
                CYAN, RESET, g.id, badge, g.objective, DIM, g.created_at, RESET
            );
        }
    }
    println!(
        "{}╰────────────────────────────────────────────────────────────────────────────{}",
        CYAN, RESET
    );
}

#[cfg(test)]
mod engine_tests {
    use super::*;

    #[test]
    fn extract_artifact_query_terms_skips_short_followups_and_stopwords() {
        assert!(extract_artifact_query_terms("ok").is_empty());
        assert!(extract_artifact_query_terms("yapalım").is_empty());
        assert!(extract_artifact_query_terms("başka eksik varmı sence").is_empty());
        let terms = extract_artifact_query_terms("proxy.mjs içinde thinkingConfig ayarına bak");
        assert!(terms.contains(&"proxy.mjs".to_string()));
        assert!(terms.contains(&"thinkingconfig".to_string()));
    }

    #[test]
    fn extract_artifact_query_terms_strips_urls() {
        assert!(extract_artifact_query_terms(
            "https://www.trendyol.com/chiconom/vox-pro-p-1132347404?link_userID=123&product_free=1"
        )
        .is_empty());
    }

    #[test]
    fn score_artifact_match_rejects_substring_false_positives_and_matches_exact_tokens() {
        let art = KnowledgeArtifact {
            ts: "2026-11-23 11:37:46".to_string(),
            project: "remasterhr".to_string(),
            files: vec![
                "/Users/u/apps/remasterhr/backend/src/routes/enterprise/bulk.ts".to_string(),
            ],
            summary: "enterprise bulk upload validation fix".to_string(),
        };
        // "bul" must NOT substring-match "bulk.ts"
        let noisy = extract_artifact_query_terms(
            "ps5 uyumlu ucuza ürün bul ozaman bana fp olan kalitesiz kesinlikle olmasın",
        );
        assert_eq!(score_artifact_match(&noisy, &art), None);

        // Exact file token MUST match
        let real = extract_artifact_query_terms("bulk.ts içindeki enterprise endpointine bak");
        assert!(score_artifact_match(&real, &art).is_some());
    }

    #[test]
    fn score_artifact_match_rejects_generic_turkish_fillers_and_out_of_workspace_noise() {
        let stale = KnowledgeArtifact {
            ts: "2026-11-08 21:58:57".to_string(),
            project: "saylonconverter".to_string(),
            files: vec!["/Users/u/apps/saylonconverter/backend/semantic_columns.py".to_string()],
            summary: "canlıya al bunu bakalım sonra test et son bu sistemleri canlı üzerinden"
                .to_string(),
        };
        let q = extract_artifact_query_terms(
            "https://converter.saylonconnect.com/result?id=b592&tab=preview mesela bunda kesir çizgileri bozuk tekrar oluşturmadık sanırım son güncelleme den sonra",
        );
        assert_eq!(score_artifact_match(&q, &stale), None);

        let cfg_art = KnowledgeArtifact {
            ts: "2026-11-10 16:32:28".to_string(),
            project: "saylonconverter".to_string(),
            files: vec!["/Users/u/.spavn/config.json".to_string()],
            summary: "model ayarlarını güncelle".to_string(),
        };
        assert!(!artifact_has_file_in_cwd(
            "/Users/u/apps/saylonconverter",
            &cfg_art
        ));
        assert!(artifact_has_file_in_cwd(
            "/Users/u/apps/saylonconverter",
            &stale
        ));

        // Even an identical conversational summary must NOT match without a concrete file hit.
        let chat_art = KnowledgeArtifact {
            ts: "2026-11-30 21:15:08".to_string(),
            project: "telya".to_string(),
            files: vec!["/Users/u/apps/telya/cmd/telya/wa_slm_shadow.go".to_string()],
            summary: "sıradan devam edelim".to_string(),
        };
        let chat_q = extract_artifact_query_terms("sıradan devam edelim");
        assert_eq!(score_artifact_match(&chat_q, &chat_art), None);
    }

    #[test]
    fn role_from_str_handles_aliases_and_unknown() {
        assert_eq!(
            AgentRoleKey::parse_alias("coder"),
            Some(AgentRoleKey::Coder)
        );
        assert_eq!(
            AgentRoleKey::parse_alias("  CODE "),
            Some(AgentRoleKey::Coder)
        );
        assert_eq!(
            AgentRoleKey::parse_alias("incele"),
            Some(AgentRoleKey::Reviewer)
        );
        assert_eq!(
            AgentRoleKey::parse_alias("güvenlik"),
            Some(AgentRoleKey::Security)
        );
        assert_eq!(
            AgentRoleKey::parse_alias("otomatik"),
            Some(AgentRoleKey::Auto)
        );
        assert_eq!(AgentRoleKey::parse_alias("bogus"), None);
    }

    #[test]
    fn phase_from_str_and_toggle_roundtrip() {
        assert_eq!(AgentPhase::parse_alias("plan"), Some(AgentPhase::Plan));
        assert_eq!(AgentPhase::parse_alias("tasarım"), Some(AgentPhase::Plan));
        assert_eq!(AgentPhase::parse_alias("uygula"), Some(AgentPhase::Code));
        assert_eq!(AgentPhase::parse_alias("nope"), None);
        assert_eq!(AgentPhase::Plan.toggled(), AgentPhase::Code);
        assert_eq!(AgentPhase::Code.toggled(), AgentPhase::Plan);
        assert!(AgentPhase::Plan.preamble().is_some());
        assert!(AgentPhase::Code.preamble().is_none());
    }

    #[test]
    fn dispatch_role_routes_by_keyword_score() {
        assert_eq!(
            dispatch_role_from_prompt("review the diff and denetle edge cases"),
            AgentRoleKey::Reviewer
        );
        assert_eq!(
            dispatch_role_from_prompt("fix the security vulnerability (zafiyet)"),
            AgentRoleKey::Security
        );
        assert_eq!(
            dispatch_role_from_prompt("add unit tests and pytest coverage"),
            AgentRoleKey::Test
        );
        assert_eq!(
            dispatch_role_from_prompt("update the readme and dokümantasyon"),
            AgentRoleKey::Docs
        );
        assert_eq!(
            dispatch_role_from_prompt("refactor this module and cleanup dead code"),
            AgentRoleKey::Refactor
        );
        assert_eq!(
            dispatch_role_from_prompt("implement the new streaming feature"),
            AgentRoleKey::Coder
        );
        // Research routes on its own keywords, but implementation intent still wins the tie.
        assert_eq!(
            dispatch_role_from_prompt("llama.cpp son sürümünde spec-draft nasıl çalışıyor araştır"),
            AgentRoleKey::Research
        );
        assert_eq!(
            dispatch_role_from_prompt("research the latest vLLM release notes"),
            AgentRoleKey::Research
        );
        assert_eq!(
            dispatch_role_from_prompt("fix the crash and research the upstream issue"),
            AgentRoleKey::Coder
        );
    }

    #[test]
    fn dispatch_role_ignores_keywords_inside_words_and_urls() {
        // A comparison request whose SharePoint link names `Test Bulguları.xlsx` was
        // routed to TEST and told to write tests.
        assert_eq!(
            dispatch_role_from_prompt(
                "şu bulguları bizim sistemle karşılaştır https://x.sharepoint.com/Doc.aspx?file=Test%20Bulgular.xlsx"
            ),
            AgentRoleKey::Coder
        );
        assert_eq!(
            dispatch_role_from_prompt("bump to the latest release of the community crate"),
            AgentRoleKey::Coder
        );
        // Turkish suffixes on a keyword still route.
        assert_eq!(
            dispatch_role_from_prompt("review this code"),
            AgentRoleKey::Reviewer
        );
        assert_eq!(
            dispatch_role_from_prompt("testleri yaz"),
            AgentRoleKey::Test
        );
        // Combined fix + test directive ("düzeltip testini yaz") routes to Coder, not Test.
        assert_eq!(
            dispatch_role_from_prompt("fix the critical bug and write a test"),
            AgentRoleKey::Coder
        );
        // Turkish capital dotted 'İ' normalizes cleanly and Security beats Coder on 1-1 ties.
        assert_eq!(
            dispatch_optional_role_from_prompt("audit & review this module"),
            Some(AgentRoleKey::Reviewer)
        );
        assert_eq!(
            dispatch_optional_role_from_prompt("fix the security issue"),
            Some(AgentRoleKey::Security)
        );
    }

    #[test]
    fn detect_secrets_finds_known_patterns() {
        let aws = "AKIAIOSFODNN7EXAMPLE";
        assert!(detect_secrets_in_text(&format!("export key={aws}")).contains(&"aws-access-key"));
        let gh = "ghp_000000000000000000000000000000000000";
        assert!(detect_secrets_in_text(&format!("token: {gh}")).contains(&"github-token"));
        let pk = "-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----";
        assert!(detect_secrets_in_text(pk).contains(&"private-key"));
        assert!(detect_secrets_in_text("nothing sensitive here").is_empty());
        // Kısa / sahte tokenlar yanlış pozitif üretmemeli
        assert!(detect_secrets_in_text("AKIA123").is_empty());
    }

    #[test]
    fn scrub_secrets_redacts_long_tokens_only() {
        let gh = "ghp_000000000000000000000000000000000000";
        let out = scrub_secrets(&format!("token={gh} done"));
        assert!(!out.contains(gh));
        assert!(out.contains("[REDACTED:github-token]"));

        let pk = "-----BEGIN PRIVATE KEY-----\nMIIEvQ==\n-----END PRIVATE KEY-----";
        let out2 = scrub_secrets(&format!("before {pk} after"));
        assert!(!out2.contains("MIIEvQ"));
        assert!(out2.contains("[REDACTED:private-key]"));
        assert!(out2.starts_with("before "));
        assert!(out2.ends_with(" after"));

        // Kısa eşleşmeler (örn. "AIza123") dokunulmaz kalmalı
        let short = "AIza123";
        assert_eq!(scrub_secrets(short), short);
    }

    #[test]
    fn shell_command_mutates_flags_writes_but_not_read_only_probes() {
        for cmd in [
            "ssh m3 'sed -i \"\" s/262144/131072/ ~/.config/llama-swap/config.yaml'",
            "rm -rf ~/.lmstudio/models/bartowski/devstral-small-2",
            "cd ~/x && cp -p config.yaml config.yaml.bak",
            "echo hi > /tmp/out.txt",
            "echo hi >> notes.md",
            "ssh m3 'python3 - <<PY\nopen(p,\"w\").write(txt)\nPY'",
            "cargo install ripgrep",
            "git commit -m x",
            "hf download org/repo x.gguf",
        ] {
            assert!(shell_command_mutates(cmd), "should flag: {cmd}");
        }
        for cmd in [
            "grep -n foo src/*.rs",
            "cargo test 2>&1 | tail -20",
            "ls -la >/dev/null",
            "cat config.yaml",
            "git add -p && git status",
            "ssh m3 'ps -Ao pid,command | grep [l]lama-server'",
            "python3 -c 'print(1 if 3 > 2 else 0)'",
            "echo platform info",
            "curl -s http://127.0.0.1:8000/v1/models",
            "awk '{print $1}' f | sort -h",
        ] {
            assert!(!shell_command_mutates(cmd), "should not flag: {cmd}");
        }
    }

    #[test]
    fn audit_records_stay_one_per_line_under_concurrency_and_glued_lines_still_parse() {
        let home = std::env::temp_dir().join(format!(
            "spavn-audit-conc-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&home).unwrap();
        crate::test_support::with_spavn_home(&home, || {
            let handles: Vec<_> = (0..8)
                .map(|t| {
                    std::thread::spawn(move || {
                        AUDIT_CAPTURE.with(|c| c.set(true));
                        for i in 0..25 {
                            record_audit_action(
                                "file_edit",
                                "deepseek-v4.1-flash",
                                "local",
                                &format!("f{t}-{i}.rs"),
                                1,
                                1,
                                "p",
                            );
                        }
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            let day = spavn_dir()
                .join("audit")
                .join(format!("{}.jsonl", today_ymd()));
            let raw = fs::read_to_string(&day).unwrap();
            assert_eq!(raw.lines().count(), 200, "every record on its own line");
            assert!(raw.lines().all(|l| l.matches("\"ts\":").count() == 1));
            let (recs, valid) = load_audit_records(1000, None);
            assert_eq!(recs.len(), 200);
            assert!(valid, "concurrent appends must keep the hash chain intact");
            assert!(recs.iter().all(|r| r.model == "deepseek-v4.1-flash"));

            // A legacy glued line (`{…}{…}`) yields both records instead of being dropped.
            let lines: Vec<&str> = raw.lines().collect();
            let glued = format!("{}{}\n", lines[0], lines[1]);
            let parsed = parse_audit_lines(&glued);
            assert_eq!(parsed.len(), 2);
        });
        let _ = fs::remove_dir_all(&home);
    }
}
