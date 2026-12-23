//! Native and OMP-compatible project rules ([`.spavn/rules`] / [`.omp/rules`]).
//!
//! Each rule file is Markdown with optional YAML-ish frontmatter:
//!
//! ```markdown
//! ---
//! description: Main thread callback içinde bloklayan çağrı yasak
//! condition: "(?i)Runtime\\.getRuntime\\(\\)\\.exec|ProcessBuilder|waitFor\\("
//! scope: "tool:edit(app/src/main/**/*.kt), tool:write(app/src/main/**/*.kt)"
//! action: block
//! ---
//! Main thread'de Process.waitFor çağırma; işi arka plan executor'a taşı.
//! ```
//!
//! Frontmatter follows OMP's rule schema (ported semantics):
//! - `enabled: false` omits the rule
//! - `always` / `alwaysApply: true` → full body injected into the prompt
//! - `description` without a trigger → listed in the rulebook (read on demand)
//! - `condition` (string, array, or flow list) → regex evaluated on `edit`/`write`
//!   against the content being written; legacy `ttsr_trigger` accepted
//! - condition tokens that look like file globs (`*.rs`) are inferred into
//!   `tool:edit(glob)` / `tool:write(glob)` scope with catch-all `.*`
//! - `astCondition` → ast-grep patterns, evaluated on the resulting file after
//!   edit when `ast-grep`/`sg` is installed (never required)
//! - `scope` accepts comma-separated tokens with parenthesized globs
//! - `globs`, `agents`, `question` are parsed and surfaced in the prompt list
//! - `action: block` rejects the write; `action: remind` (default) appends a
//!   warning to the tool result so the model sees it in the same turn.
//!
//! Discovery mirrors OMP providers, highest priority first:
//! 1. `<repo>/.spavn/rules` (native)
//! 2. `<repo>/.omp/rules` (OMP compatibility)
//! 3. ancestor `.agent/rules`, `.agents/rules` (walk from cwd to repo root)
//! 4. `~/.spavn/rules`, then `~/.omp/agent/rules`, `~/.agent/rules`, `~/.agents/rules`
//!
//! Rule names are deduplicated first-wins.

use regex::Regex;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const RULES_BUDGET_FULL: usize = 6000;
const RULES_BUDGET_COMPACT: usize = 3000;
const MAIN_AGENT_NAME: &str = "main";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleAction {
    Remind,
    Block,
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub name: String,
    pub path: PathBuf,
    pub body: String,
    pub description: String,
    pub always: bool,
    pub condition_raw: String,
    /// Regex patterns (omp `condition` / legacy `ttsr_trigger`).
    pub condition: Vec<String>,
    /// ast-grep patterns (omp `astCondition`).
    pub ast_condition: Vec<String>,
    pub question: String,
    pub globs: Vec<String>,
    pub agents: Vec<String>,
    pub scope: Vec<String>,
    pub action: RuleAction,
}

impl Rule {
    pub fn is_trigger(&self) -> bool {
        !self.condition.is_empty() || !self.ast_condition.is_empty()
    }

    fn applies_to_agent(&self, agent: &str) -> bool {
        if self.agents.is_empty() {
            return true;
        }
        self.agents.iter().any(|pattern| {
            let p = pattern.to_ascii_lowercase();
            p == agent || glob_matches(&p, agent)
        })
    }
}

/// Walks upward from `cwd` to the repository root (`.git` or `.spavn/`).
pub fn find_project_root(cwd: &Path) -> PathBuf {
    let absolute = crate::guard::strip_windows_verbatim(
        cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf()),
    );
    let home = crate::config::home_dir();
    let home = crate::guard::strip_windows_verbatim(home.canonicalize().unwrap_or(home));
    let mut cur = Some(absolute.as_path());
    let mut depth = 0usize;
    while let Some(dir) = cur {
        if dir.join(".spavn").is_dir() || dir.join(".git").exists() {
            return dir.to_path_buf();
        }
        if dir == home.as_path() || depth >= 10 {
            break;
        }
        depth += 1;
        cur = dir.parent();
    }
    absolute
}

fn unquote(val: &str) -> String {
    let v = val.trim();
    if v.len() >= 2 {
        let bytes = v.as_bytes();
        if bytes[0] == b'"' && bytes[v.len() - 1] == b'"' {
            let inner = &v[1..v.len() - 1];
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                if c != '\\' {
                    out.push(c);
                    continue;
                }
                match chars.next() {
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            }
            return out;
        }
        if bytes[0] == b'\'' && bytes[v.len() - 1] == b'\'' {
            return v[1..v.len() - 1].replace("''", "'");
        }
    }
    v.to_string()
}

/// Splits a comma-separated value respecting quotes and `()[]{}` nesting, and strips `[ ]`.
fn split_tokens(raw: &str) -> Vec<String> {
    let s = raw.trim();
    let s = s
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(s);
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    for ch in s.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote.is_some() {
            current.push(ch);
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            current.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            '(' => {
                paren += 1;
                current.push(ch);
            }
            ')' => {
                paren = (paren - 1).max(0);
                current.push(ch);
            }
            '[' => {
                bracket += 1;
                current.push(ch);
            }
            ']' => {
                bracket = (bracket - 1).max(0);
                current.push(ch);
            }
            '{' => {
                brace += 1;
                current.push(ch);
            }
            '}' => {
                brace = (brace - 1).max(0);
                current.push(ch);
            }
            ',' if paren == 0 && bracket == 0 && brace == 0 => {
                let t = unquote(current.trim());
                if !t.is_empty() {
                    tokens.push(t);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let t = unquote(current.trim());
    if !t.is_empty() {
        tokens.push(t);
    }
    tokens
}

fn parse_frontmatter(raw: &str) -> (Vec<(String, Vec<String>)>, String) {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if !trimmed.starts_with("---") {
        return (Vec::new(), raw.to_string());
    }
    let after = &trimmed[3..];
    let after = after
        .strip_prefix("\r\n")
        .or_else(|| after.strip_prefix('\n'))
        .unwrap_or(after);
    let mut offset = 0usize;
    let mut end: Option<(usize, usize)> = None;
    for line in after.split_inclusive('\n') {
        let l = line.trim();
        if l == "---" || l == "..." {
            end = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let Some((fm_end, body_start)) = end else {
        return (Vec::new(), raw.to_string());
    };
    let fm = &after[..fm_end];
    let body = after[body_start..].trim().to_string();
    let mut kv: Vec<(String, Vec<String>)> = Vec::new();
    let mut list_key: Option<String> = None;
    for line in fm.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("-"))
        {
            if let Some(key) = &list_key {
                if let Some((_, vals)) = kv.iter_mut().rev().find(|(k, _)| k == key) {
                    let v = unquote(item.trim());
                    if !v.is_empty() {
                        vals.push(v);
                    }
                    continue;
                }
            }
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if v.is_empty() {
                kv.push((key.clone(), Vec::new()));
                list_key = Some(key);
            } else if v.starts_with('[') && v.ends_with(']') {
                kv.push((key, split_tokens(v)));
                list_key = None;
            } else {
                kv.push((key, vec![unquote(v)]));
                list_key = None;
            }
        }
    }
    (kv, body)
}

fn fm_first<'a>(kv: &'a [(String, Vec<String>)], key: &str) -> &'a str {
    kv.iter()
        .rev()
        .find(|(k, _)| k == key)
        .and_then(|(_, vals)| vals.first())
        .map(String::as_str)
        .unwrap_or("")
}

fn fm_all(kv: &[(String, Vec<String>)], key: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (k, vals) in kv.iter().rev() {
        if k == key {
            out.extend(vals.iter().cloned());
            break;
        }
    }
    out
}

fn truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "1" | "on"
    )
}

fn is_likely_file_glob(value: &str) -> bool {
    let token = value.trim();
    if token.is_empty() {
        return false;
    }
    if token
        .chars()
        .any(|c| matches!(c, '\\' | '^' | '$' | '+' | '|' | '(' | ')'))
    {
        return false;
    }
    if !token
        .chars()
        .any(|c| matches!(c, '?' | '*' | '[' | ']' | '{' | '}'))
    {
        return false;
    }
    if token.contains('/') {
        return true;
    }
    if let Some(rest) = token.strip_prefix("*.") {
        return !rest.is_empty() && !rest.contains('/') && !rest.contains(char::is_whitespace);
    }
    false
}

fn parse_rule_file(path: &Path, raw: &str) -> Option<Rule> {
    let (kv, body) = parse_frontmatter(raw);
    if matches!(
        fm_first(&kv, "enabled").to_ascii_lowercase().as_str(),
        "false" | "no" | "0" | "off"
    ) {
        return None;
    }
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("rule")
        .to_string();
    let description = fm_first(&kv, "description").to_string();
    let always = truthy(fm_first(&kv, "always")) || truthy(fm_first(&kv, "alwaysapply"));
    let mut raw_conditions = fm_all(&kv, "condition");
    if raw_conditions.is_empty() {
        raw_conditions = fm_all(&kv, "ttsr_trigger");
    }
    if raw_conditions.is_empty() {
        raw_conditions = fm_all(&kv, "ttsrtrigger");
    }
    let ast_condition = fm_all(&kv, "astcondition");
    let question = fm_first(&kv, "question").trim().to_string();
    let globs = {
        let g = fm_all(&kv, "globs");
        g.iter().flat_map(|v| split_tokens(v)).collect::<Vec<_>>()
    };
    let agents = {
        let a = fm_all(&kv, "agents");
        a.iter()
            .flat_map(|v| split_tokens(v))
            .map(|s| s.to_ascii_lowercase())
            .collect::<Vec<_>>()
    };
    let mut scope: Vec<String> = fm_all(&kv, "scope")
        .iter()
        .flat_map(|v| split_tokens(v))
        .collect();

    let mut condition: Vec<String> = Vec::new();
    let mut inferred_scope: Vec<String> = Vec::new();
    for token in &raw_conditions {
        let token = token.trim().to_string();
        if token.is_empty() {
            continue;
        }
        if is_likely_file_glob(&token) {
            for tool in ["edit", "write"] {
                inferred_scope.push(format!("tool:{tool}({token})"));
            }
            continue;
        }
        condition.push(token);
    }
    if condition.is_empty() && !inferred_scope.is_empty() {
        condition.push(".*".to_string());
    }
    scope.extend(inferred_scope);
    if scope.is_empty() && !globs.is_empty() {
        scope = globs.clone();
    }

    let action = match fm_first(&kv, "action").to_ascii_lowercase().as_str() {
        "block" | "deny" | "error" => RuleAction::Block,
        _ => RuleAction::Remind,
    };
    if body.trim().is_empty()
        && description.is_empty()
        && condition.is_empty()
        && ast_condition.is_empty()
        && question.is_empty()
    {
        return None;
    }
    Some(Rule {
        name,
        path: path.to_path_buf(),
        body,
        description,
        always,
        condition_raw: raw_conditions.join(" | "),
        condition,
        ast_condition,
        question,
        globs,
        agents,
        scope,
        action,
    })
}

fn collect_rule_dirs(cwd: &Path) -> Vec<PathBuf> {
    let root = find_project_root(cwd);
    let root_abs = root.canonicalize().unwrap_or_else(|_| root.clone());
    let cwd_abs = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let mut dirs = vec![root.join(".spavn/rules"), root.join(".omp/rules")];
    let mut cur = Some(cwd_abs.as_path());
    while let Some(dir) = cur {
        if dir.starts_with(&root_abs) {
            dirs.push(dir.join(".agent/rules"));
            dirs.push(dir.join(".agents/rules"));
        }
        if dir == root_abs.as_path() {
            break;
        }
        cur = dir.parent();
    }
    let user_spavn = crate::config::spavn_dir();
    dirs.push(user_spavn.join("rules"));
    let home = crate::config::home_dir();
    dirs.push(home.join(".omp/agent/rules"));
    dirs.push(home.join(".agent/rules"));
    dirs.push(home.join(".agents/rules"));
    dirs
}

const BUILTIN_RULES: &[(&str, &str)] = &[
    (
        "rs-box-leak",
        "---\ndescription: Never use Box::leak - it intentionally leaks memory\ncondition: \"Box::leak\"\nscope: \"tool:edit(*.rs), tool:write(*.rs)\"\naction: remind\n---\nNever use `Box::leak` to satisfy a lifetime. Use `Arc<T>`, `LazyLock`/`OnceLock`, owned `String`, or owned captured values instead.\n",
    ),
    (
        "rs-future-prelude",
        "---\ndescription: Use Future not std::future::Future - it's in the prelude\ncondition: \"std::future::Future\"\nscope: \"tool:edit(*.rs), tool:write(*.rs)\"\naction: remind\n---\nUse `Future` (prelude in Rust 2024; add one `use std::future::Future;` for older editions) instead of repeating `std::future::Future`.\n",
    ),
    (
        "rs-lazylock",
        "---\ndescription: Prefer std::sync::LazyLock over OnceLock and once_cell\ncondition:\n  - \"once_cell::\"\n  - \"OnceLock::new\"\nscope: \"tool:edit(*.rs), tool:write(*.rs)\"\naction: remind\n---\nPrefer `std::sync::LazyLock` when the initializer is known at declaration time. Keep `OnceLock` only when runtime input is required (`set` later).\n",
    ),
    (
        "rs-match-ergonomics",
        "---\ndescription: Use match ergonomics instead of ref/ref mut patterns\ncondition:\n  - \"\\\\(ref mut \"\n  - \"\\\\(ref [a-z_]\"\nscope: \"tool:edit(*.rs), tool:write(*.rs)\"\naction: remind\n---\nUse match ergonomics instead of explicit `ref`/`ref mut` patterns: match on `&value`/`&mut value` and let bindings receive references.\n",
    ),
    (
        "rs-result-type",
        "---\ndescription: Result type aliases must include a defaulted error type parameter\ncondition: \"type\\\\s+Result<[A-Za-z_]\\\\w*>\\\\s*=\"\nscope: \"tool:edit(*.rs), tool:write(*.rs)\"\naction: remind\n---\n`Result` aliases must expose the error type as a defaulted parameter: `pub type Result<T, E = anyhow::Error> = std::result::Result<T, E>;`\n",
    ),
];

fn load_rules_from_dirs(dirs: &[PathBuf]) -> Vec<Rule> {
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut rules = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "md" | "mdc"))
                        .unwrap_or(false)
            })
            .collect();
        paths.sort();
        for path in paths {
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let Some(rule) = parse_rule_file(&path, &raw) else {
                continue;
            };
            if !rule.applies_to_agent(MAIN_AGENT_NAME) {
                continue;
            }
            if seen_names.insert(rule.name.clone()) {
                rules.push(rule);
            }
        }
    }
    for (name, raw) in BUILTIN_RULES {
        if seen_names.contains(*name) {
            continue;
        }
        let path = PathBuf::from(format!("<builtin>/{}.md", name));
        if let Some(rule) = parse_rule_file(&path, raw) {
            if seen_names.insert(rule.name.clone()) {
                rules.push(rule);
            }
        }
    }
    rules
}

pub fn discover_rules(cwd: &Path) -> Vec<Rule> {
    load_rules_from_dirs(&collect_rule_dirs(cwd))
}

/// Discovers rules rooted at `root` (tests and callers without a nested cwd).
pub fn discover_rules_in_root(root: &Path) -> Vec<Rule> {
    discover_rules(root)
}

fn resolve_rule_target(cwd: &Path, root: &Path, raw_path: &str) -> Option<(String, PathBuf)> {
    let raw = raw_path.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some((host, _)) = raw.split_once(":/") {
        if !host.contains('/') {
            return None;
        }
    }
    let cwd_abs = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let root_abs = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let expanded = crate::config::expand_user_path(raw);
    let actual = if expanded.is_absolute() {
        expanded
    } else {
        cwd_abs.join(&expanded)
    };
    let rel = actual.strip_prefix(&root_abs).ok()?.to_path_buf();
    let s = rel.to_string_lossy().replace('\\', "/");
    let s = s.trim_start_matches("./").to_string();
    if s.is_empty() || s.starts_with("../") {
        None
    } else {
        Some((s, actual))
    }
}

fn segment_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => c == t[j - 1] && dp[i - 1][j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

fn glob_segments(pat: &[&str], path: &[&str]) -> bool {
    let Some((first, rest)) = pat.split_first() else {
        return path.is_empty();
    };
    if *first == "**" {
        for i in 0..=path.len() {
            if glob_segments(rest, &path[i..]) {
                return true;
            }
        }
        return false;
    }
    let Some((seg, path_rest)) = path.split_first() else {
        return false;
    };
    segment_match(first, seg) && glob_segments(rest, path_rest)
}

pub fn glob_matches(pattern: &str, rel_path: &str) -> bool {
    let pattern = pattern.trim().replace('\\', "/");
    let path = rel_path.trim().replace('\\', "/");
    if pattern.is_empty() {
        return true;
    }
    let candidate = if !pattern.contains('/') && path.contains('/') {
        path.rsplit('/').next().unwrap_or(&path).to_string()
    } else {
        path
    };
    let pat_segs: Vec<&str> = pattern.trim_start_matches("./").split('/').collect();
    let path_segs: Vec<&str> = candidate.trim_start_matches("./").split('/').collect();
    glob_segments(&pat_segs, &path_segs)
}

fn scope_matches(rule: &Rule, tool: &str, rel_path: &str) -> bool {
    if rule.scope.is_empty() {
        return true;
    }
    rule.scope.iter().any(|entry| {
        let e = entry.trim();
        if let Some(inner) = e.strip_prefix("tool:") {
            if let (Some(open), Some(close)) = (inner.find('('), inner.rfind(')')) {
                if close <= open {
                    return false;
                }
                let tool_name = inner[..open].trim();
                let glob = inner[open + 1..close].trim();
                return tool_name == tool && glob_matches(glob, rel_path);
            }
            return inner.trim() == tool;
        }
        glob_matches(e, rel_path)
    })
}

/// Trust boundary for project-supplied executable policy (hooks and `.spavn/checks`).
///
/// Declarative rules/context files are data and always load. Scripts execute arbitrary
/// code, so a git checkout must be explicitly trusted in `~/.spavn/trusted-projects`
/// (one canonical project root per line) or via `SPAVN_TRUST_PROJECT=1`. Non-git
/// directories are local user-created workspaces and run by default. `SPAVN_UNTRUSTED=1`
/// forces false for tests/tools.
pub fn is_project_trusted_for_execution(root: &Path) -> bool {
    crate::profile::is_trusted_root(root)
}

fn scope_allows_text(rule: &Rule) -> bool {
    if rule.scope.is_empty() {
        return true;
    }
    rule.scope.iter().any(|s| {
        let t = s.trim().to_ascii_lowercase();
        t == "text" || t == "thinking"
    })
}

/// TTSR-style warning pass over a completed assistant message (ported from OMP's
/// `TtsrManager`: regex conditions with text/thinking scope inject a rule reminder).
pub fn text_rule_warnings(cwd: &Path, text: &str) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let rules = discover_rules(cwd);
    let mut out = Vec::new();
    for rule in &rules {
        if rule.condition.is_empty() || !scope_allows_text(rule) {
            continue;
        }
        if condition_matches(rule, text) {
            let msg = warning_text(rule, false);
            if !out.contains(&msg) {
                out.push(msg);
            }
        }
    }
    out
}

fn regex_matches(pattern: &str, content: &str) -> bool {
    match Regex::new(pattern.trim()) {
        Ok(re) => re.is_match(content),
        // Malformed regex must not crash the harness; treat as literal text.
        Err(_) => content.contains(pattern.trim()),
    }
}

fn condition_matches(rule: &Rule, content: &str) -> bool {
    rule.condition
        .iter()
        .any(|pattern| regex_matches(pattern, content))
}

fn ast_grep_bin() -> Option<&'static str> {
    ["ast-grep", "sg"].into_iter().find(|bin| {
        Command::new(bin)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

fn ast_condition_matches(rule: &Rule, file_path: &Path) -> bool {
    if rule.ast_condition.is_empty() {
        return false;
    }
    let Some(bin) = ast_grep_bin() else {
        return false;
    };
    for pattern in &rule.ast_condition {
        let out = Command::new(bin)
            .args([
                "run",
                "--pattern",
                pattern,
                "--json=compact",
                "--color",
                "never",
            ])
            .arg(file_path)
            .output();
        if let Ok(out) = out {
            if !out.stdout.iter().all(u8::is_ascii_whitespace) {
                return true;
            }
        }
    }
    false
}

fn warning_text(rule: &Rule, post_block: bool) -> String {
    let label = if post_block {
        "SPAVN RULE VIOLATION (block rule matched full file)"
    } else {
        "SPAVN RULE WARNING"
    };
    format!(
        "[{}: {}] {}\n(rule file: {})",
        label,
        rule.name,
        rule.body.trim(),
        rule.path.display()
    )
}

fn block_text(rule: &Rule) -> String {
    format!(
        "[SPAVN RULE BLOCKED: {}] {}\nRule file: {}\nThis edit was rejected by deterministic project policy. Fix the change and retry.",
        rule.name,
        rule.body.trim(),
        rule.path.display()
    )
}

/// Evaluates trigger rules before applying an `edit`/`write`. `new_content` is the text the
/// tool is about to insert (new_text for edit, full content for write). Returns warnings for
/// `remind` rules or an Err blocking message for `block` rules.
pub fn check_edit_content(
    cwd: &Path,
    tool: &str,
    raw_path: &str,
    new_content: &str,
) -> Result<Vec<String>, String> {
    let root = find_project_root(cwd);
    let rules = discover_rules(cwd);
    if rules.is_empty() {
        return Ok(Vec::new());
    }
    let Some((rel, _)) = resolve_rule_target(cwd, &root, raw_path) else {
        return Ok(Vec::new());
    };
    let mut warnings = Vec::new();
    for rule in &rules {
        if rule.condition.is_empty() || !scope_matches(rule, tool, &rel) {
            continue;
        }
        if !condition_matches(rule, new_content) {
            continue;
        }
        match rule.action {
            RuleAction::Block => return Err(block_text(rule)),
            RuleAction::Remind => warnings.push(warning_text(rule, false)),
        }
    }
    Ok(warnings)
}

/// Secondary pass after a successful edit/write: runs regex and ast-grep trigger rules against
/// the resulting file (catches conditions spanning untouched lines) and returns warnings not
/// already emitted by [`check_edit_content`]. Block rules that only match the full file are
/// surfaced as warnings because the write already landed.
pub fn post_edit_reminders(
    cwd: &Path,
    tool: &str,
    raw_path: &str,
    already: &[String],
) -> Vec<String> {
    let root = find_project_root(cwd);
    let rules = discover_rules(cwd);
    if rules.is_empty() {
        return Vec::new();
    }
    let Some((rel, file_path)) = resolve_rule_target(cwd, &root, raw_path) else {
        return Vec::new();
    };
    let Ok(content) = fs::read_to_string(&file_path) else {
        return Vec::new();
    };
    if content.is_empty() {
        return Vec::new();
    }
    let mut warnings = Vec::new();
    for rule in &rules {
        // Regex conditions were already checked against the inserted content by
        // `check_edit_content`; evaluating them against the whole file here would
        // re-warn on pre-existing lines after every unrelated edit. Only AST
        // conditions need the finalized file snapshot.
        if rule.ast_condition.is_empty() || !scope_matches(rule, tool, &rel) {
            continue;
        }
        if !ast_condition_matches(rule, &file_path) {
            continue;
        }
        let msg = warning_text(rule, rule.action == RuleAction::Block);
        if !already.contains(&msg) && !warnings.contains(&msg) {
            warnings.push(msg);
        }
    }
    warnings
}

fn clip_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Prompt section for rule directories: always-apply bodies, rulebook pointers, trigger summary.
pub fn prompt_section(cwd: &str, compact: bool) -> String {
    let root = find_project_root(Path::new(cwd));
    let rules = discover_rules(Path::new(cwd));
    if rules.is_empty() {
        return String::new();
    }
    let mut budget = if compact {
        RULES_BUDGET_COMPACT
    } else {
        RULES_BUDGET_FULL
    };
    let mut out = String::new();
    let root_display = root.display();

    let always: Vec<&Rule> = rules
        .iter()
        .filter(|r| r.always && !r.body.trim().is_empty())
        .collect();
    if !always.is_empty() {
        out.push_str(&format!(
            "\n## Project Rules — Always Apply (rules in {})\n",
            root_display
        ));
        for r in always {
            if budget == 0 {
                break;
            }
            let body = clip_chars(r.body.trim(), budget.min(1500));
            budget = budget.saturating_sub(body.chars().count());
            out.push_str(&format!("### {}\n{}\n", r.name, body));
        }
    }

    let book: Vec<&Rule> = rules
        .iter()
        .filter(|r| !r.always && !r.is_trigger() && !r.description.is_empty())
        .collect();
    if !book.is_empty() && budget > 0 {
        out.push_str("\n## Project Rulebook (read the file before related work)\n");
        for r in book.iter().take(20) {
            if budget == 0 {
                break;
            }
            let scope_text = if r.scope.is_empty() {
                "all files".to_string()
            } else {
                r.scope.join(", ")
            };
            let line = format!(
                "- {} ({}): {} — read `{}`\n",
                r.name,
                scope_text,
                clip_chars(&r.description, 160),
                r.path.to_string_lossy().replace('\\', "/")
            );
            budget = budget.saturating_sub(line.chars().count());
            out.push_str(&line);
        }
    }

    let triggers: Vec<&Rule> = rules.iter().filter(|r| r.is_trigger()).collect();
    if !triggers.is_empty() && budget > 0 {
        out.push_str("\n## Project Trigger Rules (checked automatically on edit/write)\n");
        for r in triggers.iter().take(20) {
            if budget == 0 {
                break;
            }
            let action = match r.action {
                RuleAction::Block => "BLOCK",
                RuleAction::Remind => "WARN",
            };
            let line = format!(
                "- {} [{}] scope={} condition=`{}`{} — {}\n",
                r.name,
                action,
                if r.scope.is_empty() {
                    "edit/write".to_string()
                } else {
                    r.scope.join(", ")
                },
                clip_chars(&r.condition_raw, 120),
                if r.ast_condition.is_empty() {
                    String::new()
                } else {
                    format!(" ast=`{}`", clip_chars(&r.ast_condition.join(" | "), 80))
                },
                clip_chars(&r.description, 120)
            );
            budget = budget.saturating_sub(line.chars().count());
            out.push_str(&line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_project(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spavn-rules-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".spavn/rules")).unwrap();
        dir
    }

    #[test]
    fn yaml_escaped_regex_condition_matches() {
        let dir = temp_project("yaml-escape");
        fs::write(
            dir.join(".spavn/rules/main-thread-blocking.md"),
            "---\ndescription: blocking\ncondition: \"(?i)waitFor\\\\(|Thread\\\\.sleep\\\\(\"\nscope: \"tool:edit(app/src/main/**/*.kt), tool:write(app/src/main/**/*.kt)\"\naction: remind\n---\nNo blocking.\n",
        )
        .unwrap();
        let warnings =
            check_edit_content(&dir, "edit", "app/src/main/java/Foo.kt", "Thread.sleep(10)")
                .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("SPAVN RULE WARNING"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn block_rule_matches_scope_and_content() {
        let dir = temp_project("block");
        fs::write(
            dir.join(".spavn/rules/main-thread.md"),
            "---\ndescription: no main-thread blocking\ncondition: \"(?i)Runtime\\.getRuntime\\(\\)\\.exec|ProcessBuilder|waitFor\\(\"\nscope: \"tool:edit(app/src/main/**/*.kt), tool:write(app/src/main/**/*.kt)\"\naction: block\n---\nMain thread'de waitFor yasak; executor kullan.\n",
        )
        .unwrap();
        let err = check_edit_content(
            &dir,
            "edit",
            "app/src/main/java/Foo.kt",
            "p.waitFor(2, SECONDS)",
        )
        .unwrap_err();
        assert!(err.contains("SPAVN RULE BLOCKED"), "{err}");
        assert!(err.contains("main-thread"));

        assert!(check_edit_content(&dir, "edit", "docs/notes.md", "p.waitFor(2)").is_ok());
        assert!(check_edit_content(
            &dir,
            "write",
            "app/src/main/java/Foo.kt",
            "executor.execute { worker() }"
        )
        .is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remind_rule_warns_and_post_pass_does_not_repeat_on_whole_file() {
        let dir = temp_project("remind");
        fs::write(
            dir.join(".spavn/rules/no-version-bump.md"),
            "---\ndescription: version bump only in release commit\ncondition: \"versionName\"\nscope: \"app/build.gradle.kts\"\naction: remind\n---\nSürüm bump'ı yalnızca release: commit'inde.\n",
        )
        .unwrap();
        let warnings = check_edit_content(
            &dir,
            "edit",
            "app/build.gradle.kts",
            "versionName = \"9.9.9\"",
        )
        .unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("SPAVN RULE WARNING"));

        fs::create_dir_all(dir.join("app")).unwrap();
        fs::write(
            dir.join("app/build.gradle.kts"),
            "versionName = \"9.9.9\"\n",
        )
        .unwrap();
        let post = post_edit_reminders(&dir, "edit", "app/build.gradle.kts", &warnings);
        assert!(post.is_empty(), "already warned: {post:?}");
        // An unrelated edit must not re-warn on pre-existing file content.
        let post2 = post_edit_reminders(&dir, "edit", "app/build.gradle.kts", &[]);
        assert!(post2.is_empty(), "unexpected whole-file re-warn: {post2:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rulebook_and_always_rules_render_in_prompt() {
        let dir = temp_project("prompt");
        fs::write(
            dir.join(".spavn/rules/style.md"),
            "---\nalways: true\n---\nUse boring code.\n",
        )
        .unwrap();
        fs::write(
            dir.join(".spavn/rules/release.md"),
            "---\ndescription: release checklist\nscope: Cargo.toml\n---\nRun cargo test before release.\n",
        )
        .unwrap();
        let section = prompt_section(dir.to_str().unwrap(), false);
        assert!(section.contains("Use boring code."), "{section}");
        assert!(section.contains("release checklist"), "{section}");
        assert!(section.contains(".spavn/rules/release.md"), "{section}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn omp_frontmatter_lists_enabled_glob_inference_and_regex_flags() {
        let dir = temp_project("omp-compat");
        fs::write(
            dir.join(".spavn/rules/rs-no-unwrap.md"),
            "---\ndescription: no unwrap in new code\ncondition:\n  - '(?i)\\.unwrap\\(\\)'\n  - 'expect\\('\nscope:\n  - 'tool:edit(*.rs)'\n  - 'tool:write(*.rs)'\naction: remind\nalwaysApply: false\nenabled: true\n---\nPrefer error propagation.\n",
        )
        .unwrap();
        fs::write(
            dir.join(".spavn/rules/disabled.md"),
            "---\nenabled: false\ncondition: 'unwrap'\naction: block\n---\nDisabled rule must not load.\n",
        )
        .unwrap();
        fs::write(
            dir.join(".spavn/rules/glob-condition.md"),
            "---\ndescription: ts glob shorthand\ncondition: '*.ts'\naction: remind\n---\nTS files: check imports.\n",
        )
        .unwrap();
        let warnings =
            check_edit_content(&dir, "edit", "src/lib.rs", "let x = value.unwrap();").unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("Prefer error propagation"));
        // disabled block rule must not block
        assert!(check_edit_content(&dir, "edit", "src/lib.rs", "unwrap").is_ok());
        // glob condition is inferred into tool:edit/write(*.ts)
        let ts = check_edit_content(&dir, "write", "src/app.ts", "const x = 1;").unwrap();
        assert!(
            ts.iter().any(|w| w.contains("TS files")),
            "inferred glob rule should fire: {ts:?}"
        );
        assert!(check_edit_content(&dir, "write", "src/app.rs", "const x = 1;").is_ok());

        let section = prompt_section(dir.to_str().unwrap(), false);
        assert!(section.contains("glob-condition"), "{section}");
        assert!(
            !section.contains("Disabled rule must not load"),
            "{section}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn execute_tool_blocks_rule_violation_and_appends_reminders() {
        let dir = temp_project("tool");
        fs::create_dir_all(dir.join("app/src/main")).unwrap();
        fs::write(
            dir.join(".spavn/rules/guard.md"),
            "---\ndescription: no blocking wait\ncondition: \"waitFor\"\nscope: \"tool:write(app/src/main/**/*.kt)\"\naction: block\n---\nUse an executor.\n",
        )
        .unwrap();
        fs::write(
            dir.join(".spavn/rules/note.md"),
            "---\ndescription: note\ncondition: \"versionName\"\nscope: \"*.kts\"\naction: remind\n---\nRelease commit only.\n",
        )
        .unwrap();
        let mut ctx = crate::tools::ToolContext::new(
            crate::tools::AccessMode::Sovereign,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        let target = dir.join("app/src/main/Foo.kt");
        let out = crate::tools::execute_tool(
            &mut ctx,
            "write",
            &serde_json::json!({
                "path": "app/src/main/Foo.kt",
                "content": "p.waitFor(2, SECONDS)"
            })
            .to_string(),
        );
        assert!(out.contains("SPAVN RULE BLOCKED"), "{out}");
        assert!(!target.exists(), "blocked write must not create the file");

        let out2 = crate::tools::execute_tool(
            &mut ctx,
            "write",
            &serde_json::json!({
                "path": "build.gradle.kts",
                "content": "versionName = \"9.9.9\""
            })
            .to_string(),
        );
        assert!(out2.starts_with("Successfully wrote"), "{out2}");
        assert!(out2.contains("SPAVN RULE WARNING"), "{out2}");
        assert!(out2.contains("Release commit only."), "{out2}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_rs_rules_load_without_project_config_and_fire_on_inserted_content() {
        let dir = temp_project("builtin");
        let warnings = check_edit_content(
            &dir,
            "write",
            "src/lib.rs",
            "fn label() -> &'static str { Box::leak(Box::new(String::new())) }",
        )
        .unwrap();
        assert!(
            warnings.iter().any(|w| w.contains("Never use `Box::leak`")),
            "{warnings:?}"
        );
        // Project rule with the same name overrides the builtin (first-wins dedup).
        fs::write(
            dir.join(".spavn/rules/rs-box-leak.md"),
            "---\ndescription: project override\ncondition: \"Box::leak\"\nscope: \"tool:write(*.rs)\"\naction: block\n---\nProject override wins.\n",
        )
        .unwrap();
        let err = check_edit_content(&dir, "write", "src/lib.rs", "Box::leak(x)").unwrap_err();
        assert!(err.contains("Project override wins"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ttsr_text_rules_match_assistant_output_only_in_text_scope() {
        let dir = temp_project("ttsr");
        fs::write(
            dir.join(".spavn/rules/claim.md"),
            "---\ndescription: do not claim tests passed without evidence\ncondition: \"(?i)all tests pass\"\nscope: \"text\"\naction: remind\n---\nShow the command and its output before claiming tests pass.\n",
        )
        .unwrap();
        fs::write(
            dir.join(".spavn/rules/file-only.md"),
            "---\ndescription: file-only rule\ncondition: \"all tests pass\"\nscope: \"tool:edit(*.rs)\"\naction: remind\n---\nFile-only.\n",
        )
        .unwrap();
        let warnings = text_rule_warnings(&dir, "All tests pass now!");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("Show the command"), "{warnings:?}");
        assert!(text_rule_warnings(&dir, "nothing to see").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trust_gate_requires_explicit_trust_for_git_checkouts() {
        let dir = temp_project("trust");
        // Non-git workspace is trusted by default.
        assert!(is_project_trusted_for_execution(&dir));
        fs::create_dir_all(dir.join(".git")).unwrap();
        // Fresh temporary git roots are not in the user's trusted-projects list.
        assert!(!is_project_trusted_for_execution(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_match_handles_double_star_and_basename_globs() {
        assert!(glob_matches("app/src/main/**/*.kt", "app/src/main/Foo.kt"));
        assert!(glob_matches(
            "app/src/main/**/*.kt",
            "app/src/main/java/com/x/Foo.kt"
        ));
        assert!(!glob_matches("app/src/main/**/*.kt", "app/src/test/Foo.kt"));
        assert!(glob_matches("*.kt", "app/src/main/Foo.kt"));
        assert!(glob_matches("**/*.kt", "Foo.kt"));
    }
}
