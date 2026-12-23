use crate::config::{agent_display_name, load_user_profile_markdown};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn current_workdir() -> String {
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_string())
}

fn context_walk_dirs(cwd: &Path) -> Vec<PathBuf> {
    let start = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let home = crate::config::home_dir();
    let home = home.canonicalize().unwrap_or(home);
    let mut dirs = Vec::new();
    let mut cur = Some(start.as_path());
    let mut depth = 0usize;
    while let Some(dir) = cur {
        dirs.push(dir.to_path_buf());
        if dir.join(".git").exists() || dir == home.as_path() || depth >= 8 {
            break;
        }
        depth += 1;
        cur = dir.parent();
    }
    dirs.reverse();
    dirs
}

fn expand_context_imports(
    content: &str,
    base_dir: &Path,
    depth: usize,
    seen: &mut std::collections::HashSet<PathBuf>,
) -> String {
    if depth >= 5 {
        return content.to_string();
    }
    let home = crate::config::home_dir();
    let mut out = String::new();
    let mut in_fence = false;
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if in_fence {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut line_out = String::new();
        let mut in_code = false;
        while i < line.len() {
            let ch = line[i..].chars().next().unwrap();
            if ch == '`' {
                in_code = !in_code;
                line_out.push(ch);
                i += 1;
                continue;
            }
            if ch == '@' && !in_code && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
                let mut end = i + 1;
                for (off, c) in line[i + 1..].char_indices() {
                    if c.is_whitespace() {
                        break;
                    }
                    end = i + 1 + off + c.len_utf8();
                }
                let mut token = &line[i + 1..end];
                while let Some(c) = token.chars().last() {
                    if matches!(
                        c,
                        '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '"' | '\''
                    ) {
                        token = &token[..token.len() - c.len_utf8()];
                    } else {
                        break;
                    }
                }
                if !token.is_empty() && !token.contains('@') && !token.starts_with("http") {
                    let path = if token == "~" {
                        Some(home.clone())
                    } else if let Some(rest) = token.strip_prefix("~/") {
                        Some(home.join(rest))
                    } else {
                        let p = Path::new(token);
                        if p.is_absolute() {
                            Some(p.to_path_buf())
                        } else {
                            Some(base_dir.join(p))
                        }
                    };
                    if let Some(path) = path {
                        if path.is_file() {
                            let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
                            if seen.insert(canon) {
                                if let Ok(imported) = fs::read_to_string(&path) {
                                    let expanded = expand_context_imports(
                                        &imported,
                                        path.parent().unwrap_or(base_dir),
                                        depth + 1,
                                        seen,
                                    );
                                    line_out.push_str(expanded.trim_end());
                                    let token_end = i + 1 + token.len();
                                    line_out.push_str(&line[token_end..end]);
                                    i = end;
                                    continue;
                                }
                            }
                        }
                    }
                }
                line_out.push(ch);
                i += 1;
                continue;
            }
            line_out.push(ch);
            i += ch.len_utf8();
        }
        out.push_str(&line_out);
        out.push('\n');
    }
    out
}

fn build_project_context(cwd: &str, compact: bool) -> String {
    const CONTEXT_BUDGET_FULL: usize = 6000;
    const STICKY_BUDGET_FULL: usize = 2000;
    let context_budget = if compact {
        CONTEXT_BUDGET_FULL / 2
    } else {
        CONTEXT_BUDGET_FULL
    };
    let sticky_budget = if compact {
        STICKY_BUDGET_FULL / 2
    } else {
        STICKY_BUDGET_FULL
    };
    let mut out = String::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let user_dir = crate::config::spavn_dir();
    let cwd_path = Path::new(cwd);
    let walk = context_walk_dirs(cwd_path);

    let mut context_files: Vec<PathBuf> = Vec::new();
    let user_candidates = [
        user_dir.join("AGENTS.md"),
        crate::config::home_dir().join(".omp/agent/AGENTS.md"),
        crate::config::home_dir().join(".agent/AGENTS.md"),
        crate::config::home_dir().join(".agents/AGENTS.md"),
    ];
    if let Some(user_agents) = user_candidates.iter().find(|p| p.is_file()) {
        context_files.push(user_agents.clone());
    }
    for dir in &walk {
        // Priority mirrors OMP: native (.spavn/.omp) > claude > agents > standalone
        // AGENTS.md/CLAUDE.md, one file per directory depth.
        for cand in [
            ".spavn/AGENTS.md",
            ".omp/AGENTS.md",
            ".claude/CLAUDE.md",
            ".agent/AGENTS.md",
            ".agents/AGENTS.md",
            "AGENTS.md",
            "CLAUDE.md",
        ] {
            let candidate = dir.join(cand);
            if candidate.is_file() {
                context_files.push(candidate);
                break;
            }
        }
    }
    let mut used = 0usize;
    for path in context_files {
        if used >= context_budget {
            break;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let base = path.parent().unwrap_or(cwd_path);
        let expanded = expand_context_imports(&raw, base, 0, &mut seen);
        let trimmed = expanded.trim();
        if trimmed.is_empty() {
            continue;
        }
        let remaining = context_budget.saturating_sub(used);
        let cap = remaining.min(if compact { 2000 } else { 4000 });
        let snippet: String = trimmed.chars().take(cap).collect();
        if snippet.trim().is_empty() {
            continue;
        }
        used += snippet.chars().count();
        out.push_str(&format!(
            "\n## Project Context ({})\n{}\n",
            path.display(),
            snippet
        ));
    }

    let mut sticky_files: Vec<PathBuf> = Vec::new();
    let user_rules = user_dir.join("RULES.md");
    if user_rules.is_file() {
        sticky_files.push(user_rules);
    }
    for dir in walk.iter().rev() {
        let mut found = None;
        for cand in [".spavn/RULES.md", ".omp/RULES.md", "RULES.md"] {
            let candidate = dir.join(cand);
            if candidate.is_file() {
                found = Some(candidate);
                break;
            }
        }
        if let Some(path) = found {
            sticky_files.push(path);
            break;
        }
    }
    let mut sticky_used = 0usize;
    for path in sticky_files {
        if sticky_used >= sticky_budget {
            break;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let base = path.parent().unwrap_or(cwd_path);
        let expanded = expand_context_imports(&raw, base, 0, &mut seen);
        let trimmed = expanded.trim();
        if trimmed.is_empty() {
            continue;
        }
        let remaining = sticky_budget.saturating_sub(sticky_used);
        let snippet: String = trimmed.chars().take(remaining).collect();
        sticky_used += snippet.chars().count();
        out.push_str(&format!(
            "\n## Sticky Project Rules ({})\n{}\n",
            path.display(),
            snippet
        ));
    }
    let decisions =
        load_project_decisions_in(&user_dir, cwd_path, if compact { 1200 } else { 2400 });
    if !decisions.trim().is_empty() {
        out.push_str(&format!(
            "\n## Project Decision Memory (architecture / product / style)\n{}\n",
            decisions.trim()
        ));
    }
    out
}

/// Stable per-project home under `~/.spavn/projects/<slug>-<hash>/`.
fn project_home_dir(spavn_home: &Path, cwd: &Path) -> PathBuf {
    let root = crate::rules::find_project_root(cwd);
    let canon = root.canonicalize().unwrap_or(root);
    let base = canon
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project");
    let slug: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-').to_string();
    let slug = if slug.is_empty() {
        "project".to_string()
    } else {
        slug
    };
    let hash = crate::tools::fnv1a_hash64(canon.to_string_lossy().as_bytes());
    spavn_home
        .join("projects")
        .join(format!("{}-{:08x}", slug, hash as u32))
}

fn legacy_project_home_dir(spavn_home: &Path, cwd: &Path) -> PathBuf {
    let new_home = project_home_dir(spavn_home, cwd);
    let name = new_home
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    spavn_home.join("memories").join(name)
}

fn project_memory_dir(spavn_home: &Path, cwd: &Path) -> PathBuf {
    project_home_dir(spavn_home, cwd).join("decisions")
}

fn decision_file(category: &str) -> Option<(&'static str, &'static str)> {
    match category.trim().to_ascii_lowercase().as_str() {
        "architecture" | "arch" | "mimari" | "karar" => Some(("architecture.md", "Architecture")),
        "product" | "urun" | "ürün" => Some(("product.md", "Product")),
        "style" | "stil" | "tercih" => Some(("style.md", "Style")),
        _ => None,
    }
}

fn load_project_decisions_in(spavn_home: &Path, cwd: &Path, budget: usize) -> String {
    let dir = project_memory_dir(spavn_home, cwd);
    let mut out = String::new();
    let mut used = 0usize;
    for (file, title) in [
        ("architecture.md", "Architecture"),
        ("product.md", "Product"),
        ("style.md", "Style"),
    ] {
        if used >= budget {
            break;
        }
        let content = fs::read_to_string(dir.join(file)).ok().or_else(|| {
            // Legacy layout (`~/.spavn/memories/<slug>-<hash>/<file>`) fallback.
            fs::read_to_string(legacy_project_home_dir(spavn_home, cwd).join(file)).ok()
        });
        let Some(content) = content else {
            continue;
        };
        let trimmed = content.trim();
        if trimmed.is_empty() {
            continue;
        }
        let remaining = budget.saturating_sub(used);
        let snippet: String = clip(trimmed, remaining.min(1200));
        used += snippet.chars().count();
        out.push_str(&format!("### {}\n{}\n", title, snippet));
    }
    out
}

/// Appends a durable project decision to the sharpshooter-style bank.
/// Categories: `architecture`, `product`, `style` (Turkish aliases `mimari`,
/// `urun`, `stil`/`tercih` also map). Deduplicates exact bullets.
pub fn record_project_decision_in(
    spavn_home: &Path,
    cwd: &Path,
    category: &str,
    text: &str,
) -> Result<PathBuf, String> {
    record_project_decision_with_source_in(spavn_home, cwd, category, text, "user")
}

/// Decision text without date/source decoration, lowercased for dedupe.
fn decision_line_text(line: &str) -> String {
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') {
        return String::new();
    }
    let body = t.trim_start_matches('-').trim();
    let mut rest = body;
    let bytes = rest.as_bytes();
    if bytes.len() >= 10 && bytes[4] == b'-' && bytes[7] == b'-' {
        rest = rest[10..].trim();
    }
    if let Some(after_open) = rest.strip_prefix('[') {
        if let Some(end) = after_open.find(']') {
            rest = after_open[end + 1..].trim_start_matches(':').trim();
        }
    } else if let Some(after_colon) = rest.strip_prefix(':') {
        rest = after_colon.trim();
    }
    rest.to_lowercase()
}

/// Same as [`record_project_decision_in`] with explicit provenance
/// (`user`, `auto`, `agent`) stored in the bullet.
pub fn record_project_decision_with_source_in(
    spavn_home: &Path,
    cwd: &Path,
    category: &str,
    text: &str,
    source: &str,
) -> Result<PathBuf, String> {
    let (file, title) = decision_file(category).ok_or_else(|| {
        format!("unknown category `{category}` (use architecture, product, style)")
    })?;
    let cleaned: String = text
        .replace(['\r', '\n'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return Err("decision text cannot be empty".to_string());
    }
    let dir = project_memory_dir(spavn_home, cwd);
    fs::create_dir_all(&dir).map_err(|e| format!("memory dir error: {e}"))?;
    let path = dir.join(file);
    let mut existing = fs::read_to_string(&path).unwrap_or_default();
    if existing.trim().is_empty() {
        // Migrate legacy bank content on first write.
        if let Ok(legacy) = fs::read_to_string(legacy_project_home_dir(spavn_home, cwd).join(file))
        {
            existing = legacy;
        }
    }
    let source = source.trim();
    let line = if source.is_empty() {
        format!(
            "- {}: {}",
            crate::spavn_engine::today_ymd(),
            clip(&cleaned, 400)
        )
    } else {
        format!(
            "- {} [{}]: {}",
            crate::spavn_engine::today_ymd(),
            source,
            clip(&cleaned, 400)
        )
    };
    let normalized_text = clip(&cleaned, 400).to_lowercase();
    if existing
        .lines()
        .any(|l| decision_line_text(l) == normalized_text)
    {
        return Ok(path);
    }
    if existing.trim().is_empty() {
        existing.push_str(&format!("# {} Decisions\n\n", title));
    }
    existing.push_str(&line);
    existing.push('\n');
    fs::write(&path, existing).map_err(|e| format!("memory write error: {e}"))?;
    Ok(path)
}

pub fn record_project_decision(cwd: &str, category: &str, text: &str) -> Result<PathBuf, String> {
    record_project_decision_in(&crate::config::spavn_dir(), Path::new(cwd), category, text)
}

/// Deterministic sharpshooter-style capture: scans user messages for durable
/// decision markers ("asla", "tercih", "never", "must", ...) and stores them
/// into the project decision bank. Runs at compaction and session exit.
pub fn capture_decisions_from_messages_in(
    spavn_home: &Path,
    cwd: &Path,
    messages: &[crate::router::ChatMessage],
) -> usize {
    let mut saved = 0usize;
    let mut seen = std::collections::HashSet::new();
    for msg in messages.iter().filter(|m| m.role == "user") {
        let Some(content) = msg.content.as_deref() else {
            continue;
        };
        for raw_line in content.lines() {
            let line = raw_line
                .trim()
                .trim_start_matches(['-', '*', '>', '•', ' '])
                .trim();
            if line.len() < 12 || line.len() > 320 || line.ends_with('?') {
                continue;
            }
            let lower = line.to_lowercase();
            let marker = [
                "asla",
                "yapma",
                "unutma",
                "kural",
                "tercih",
                "karar",
                "always",
                "never",
                "don't",
                "dont ",
                "must ",
                "prefer",
                "decision:",
                "remember",
            ]
            .iter()
            .any(|m| lower.contains(m));
            if !marker || !seen.insert(lower.clone()) {
                continue;
            }
            let category = if lower.contains("tercih")
                || lower.contains("stil")
                || lower.contains("style")
                || lower.contains("format")
            {
                "style"
            } else if lower.contains("mimari")
                || lower.contains("architecture")
                || lower.contains("pattern")
                || lower.contains("policy")
                || lower.contains("katman")
            {
                "architecture"
            } else {
                "product"
            };
            if record_project_decision_with_source_in(spavn_home, cwd, category, line, "auto")
                .is_ok()
            {
                saved += 1;
            }
            if saved >= 8 {
                return saved;
            }
        }
    }
    saved
}

pub fn capture_decisions_from_messages(
    cwd: &str,
    messages: &[crate::router::ChatMessage],
) -> usize {
    capture_decisions_from_messages_in(&crate::config::spavn_dir(), Path::new(cwd), messages)
}

fn build_workspace_repo_map(cwd: &str, compact: bool) -> String {
    let mut map = String::new();
    let root = Path::new(cwd);

    // 1. Git branch + short status (only in full/cloud mode so local KV prefix stays 100% static across edits!)
    if !compact && root.join(".git").exists() {
        if let Ok(branch_out) = Command::new("git")
            .args(["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"])
            .output()
        {
            let branch = String::from_utf8_lossy(&branch_out.stdout)
                .trim()
                .to_string();
            if !branch.is_empty() {
                map.push_str(&format!("- Git Branch: `{}`\n", branch));
            }
        }
        if let Ok(st_out) = Command::new("git")
            .args(["-C", cwd, "status", "--short"])
            .output()
        {
            let status_lines: Vec<String> = String::from_utf8_lossy(&st_out.stdout)
                .lines()
                .take(15)
                .map(|s| s.to_string())
                .collect();
            if !status_lines.is_empty() {
                map.push_str(&format!("- Dirty Files: `{}`\n", status_lines.join(", ")));
            }
        }
    }

    // 2. Top-level + src/ file tree (max 60 entries)
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(root) {
        let mut sorted: Vec<_> = entries.flatten().collect();
        sorted.sort_by_key(|e| e.file_name());
        for entry in sorted {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.')
                || name == "node_modules"
                || name == "target"
                || name == "dist"
                || name == "__pycache__"
            {
                continue;
            }
            let p = entry.path();
            if p.is_dir() {
                files.push(format!("{}/", name));
                if let Ok(sub_entries) = fs::read_dir(&p) {
                    let mut sub_sorted: Vec<_> = sub_entries.flatten().collect();
                    sub_sorted.sort_by_key(|e| e.file_name());
                    for sub in sub_sorted.into_iter().take(15) {
                        let sub_name = sub.file_name().to_string_lossy().to_string();
                        if !sub_name.starts_with('.') {
                            files.push(format!("  {}/{}", name, sub_name));
                        }
                    }
                }
            } else {
                files.push(name);
            }
            if files.len() >= 60 {
                break;
            }
        }
    }

    if !files.is_empty() {
        map.push_str("\n## Workspace Files (Turn-0 Repo Map — Do NOT run `ls` or `find` to discover these)\n");
        for f in files {
            map.push_str(&format!("- {}\n", f));
        }
    }

    // 2b. Symbol Map for src/, backend/, app/, lib/ or root (.rs, .py, .ts, .tsx, .js, .jsx, .go) with 1-based line numbers
    let mut sym_entries = Vec::new();
    for subdir in ["src", "backend", "app", "lib"] {
        let candidate = root.join(subdir);
        if candidate.is_dir() && sym_entries.len() < 20 {
            collect_symbol_map(&candidate, root, &mut sym_entries, 0);
        }
    }
    if sym_entries.is_empty() {
        collect_symbol_map(root, root, &mut sym_entries, 2);
    }
    if !sym_entries.is_empty() {
        map.push_str("\n## Symbol Map (Jump directly to line numbers with `read`)\n");
        let mut budget = if compact {
            SYMBOL_MAP_BUDGET_COMPACT
        } else {
            SYMBOL_MAP_BUDGET
        };
        for line in sym_entries.into_iter().take(20) {
            if line.len() + 3 > budget {
                break;
            }
            budget -= line.len() + 3;
            map.push_str(&format!("- {}\n", line));
        }
    }

    // 3. Hierarchical project + user context (AGENTS.md/CLAUDE.md), sticky RULES.md, and the
    // native `.spavn/rules` rulebook/trigger index. The resolver walks cwd→repo root, expands
    // `@import` tokens, and keeps the old 25-line cap out of the picture.
    map.push_str(&build_project_context(cwd, compact));
    map.push_str(&crate::rules::prompt_section(cwd, compact));

    // 4. Spavn Context Pins (`/pin`) and Active Project Goals (`/goal`)
    let pins = crate::spavn_engine::load_pins(cwd);
    if !pins.is_empty() {
        map.push_str("\n## Spavn Pinned Project Context (`/pin`)\n");
        for p in pins.into_iter().take(8) {
            map.push_str(&format!(
                "- [Pin #{}] {}\n",
                p.id,
                clip(&p.content, ITEM_BUDGET)
            ));
        }
    }
    let goals = crate::spavn_engine::load_goals(cwd);
    let active_goals: Vec<_> = goals.into_iter().filter(|g| g.state == "active").collect();
    if !active_goals.is_empty() {
        map.push_str("\n## Spavn Active Project Goals (`/goal`)\n");
        for g in active_goals.into_iter().take(5) {
            map.push_str(&format!(
                "- [Goal #{}] {}\n",
                g.id,
                clip(&g.objective, ITEM_BUDGET)
            ));
        }
    }

    map
}

fn collect_symbol_map(dir: &Path, root: &Path, out: &mut Vec<String>, depth: usize) {
    if depth > 2 || out.len() >= 20 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut vec_entries: Vec<_> = entries.flatten().collect();
    vec_entries.sort_by_key(|e| e.file_name());
    for entry in vec_entries {
        if out.len() >= 20 {
            break;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.')
            || name == "node_modules"
            || name == "target"
            || name == "__pycache__"
        {
            continue;
        }
        if path.is_dir() {
            collect_symbol_map(&path, root, out, depth + 1);
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !matches!(
            ext,
            "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "cs" | "java" | "kt" | "swift"
        ) {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let mut symbols = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if crate::tools::is_structural_outline_line(line) {
                let sig = trimmed.trim_end_matches('{').trim_end_matches(':').trim();
                let short_sig: String = sig.chars().take(48).collect();
                symbols.push(format!("L{}: `{}`", idx + 1, short_sig));
                if symbols.len() >= 8 {
                    break;
                }
            }
        }
        if !symbols.is_empty() {
            let rel = path
                .strip_prefix(root)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| name);
            out.push(format!("**{}**: {}", rel, symbols.join(", ")));
        }
    }
}

const FULL_CONSTITUTION: &str = r#"# Engineering Constitution (High-Signal Rules)
1. **Targeted Discovery (No Blind Grepping):** Every turn costs seconds — batch independent calls and never spend a turn on exploratory `ls`/`find`/`cat`/`git log`. Direct entry: a request naming a file is read on turn 1; a named symbol/command is searched or run directly. Use the Turn-0 `Workspace Files` and `Symbol Map` (with `L<line>` anchors) above to jump straight to `read(path, start_line, end_line)` or `search(pattern, path)`. `read` also takes a span spec — `read(path="src/x.rs:97-112,1066-1076")` — which is the ONLY correct way to fetch several line ranges at once, and reads `http(s)://` URLs and images directly for vision (never shell out to `curl -o /tmp/...` for images or `sed -n`/`awk`/`head`/`tail`/`cat` via `bash` for file inspection). Never run `ls`/`find` for files already listed above, and never re-read a file right after editing it (`edit`/`write` already confirms the state).
2. **Reuse Existing Architecture:** Before writing code, inspect neighboring functions/types in the target file. Match the repository's existing naming, error handling, imports, and state patterns. Never invent a parallel convention or leave dead code behind.
3. **High-Precision Surgical Edits:**
   - Prefer `edit` (`path`, `old_text`, `new_text`, or `start_line`/`end_line`) over `write` for existing files; pass the 4-hex `tag` from `read`'s `[path#TAG]` header when editing by line range so stale edits are caught immediately.
   - Include 2–4 unchanged surrounding lines in `old_text` so the match is 100% unique. Never include `123:` line-number prefixes in `old_text` or `new_text`.
   - If `edit` reports a syntax/brace warning or anchor mismatch, fix it immediately in the next step.
4. **Completeness & Zero Stubs:** Deliver complete, production-ready implementations end-to-end. Never leave `TODO`, placeholders, mock returns, or half-migrated callers. Update all affected callsites and imports before finishing.
5. **Non-Interactive Shell & Verification Gate:**
   - In `bash`, always pass non-interactive flags (`-y`, `--no-pager`, `CI=1`) and avoid blocking pagers/editors (`less`, `vim`, `git log` without `-n`).
   - After any code modification, MUST run a real verification check via `bash` (`cargo check`/`cargo test`, `pytest`, `npm test`, `node --check`, etc.) and confirm it passes before yielding to the user.
   - Never claim fixed/done without a behavioral check (test or runtime smoke) executed after the last edit; always report the verification level actually exercised (compile-only vs test vs runtime).
6. **Remote Host Symmetry:** All file tools (`read`, `edit`, `write`, `search`) accept `<host>:/path` prefixes configured in `~/.spavn/config.json` alongside `bash(host="<host>")`.
7. **Batch Independent Lookups & Single-Pass Edits:** Every tool call turn is a full model round trip. When a step needs several *independent* lookups (`read`/`search`/`glob`), emit them together as multiple `tool_calls` in ONE assistant message — never one per turn. Likewise, once files are read, emit ALL independent `edit`/`write` calls across different files (including tests asserting changed symbols/values) in ONE assistant message — never one file per turn. Never batch an `edit`/`write` with a `read` of the same file.
8. **Copy-Ready Output Discipline:** Whenever you present draft replies, message options, prompts, social posts, commands, or config snippets meant for the user to copy and paste elsewhere, ALWAYS place each option's copyable text inside a fenced code block (e.g. ```` ```text ````), never inside `>` blockquotes or wrapped in outer quotation marks. Links are not copy-paste snippets: present URLs as markdown links (`[MediaMarkt — Gümüş](https://...)`) inline in prose, lists or tables — never inside fenced code blocks.
9. **Web Research & Constraint Discipline:** Lock onto the user's explicit constraints from Turn 1 (e.g. wireless vs wired, form factor, platform, budget) and never drift away unless asked. For regional/marketplace price or product lookups, use targeted `site:` queries (e.g. `site:akakce.com`, `site:trendyol.com`) instead of unanchored queries that return unrelated countries. Batch independent search/fetch calls together, cap redundant search rounds once sufficient evidence is gathered, and do not retry URLs that returned 403/404/429.
10. **Context-Clean Analysis (`eval`, `find`, `archive`):** For multi-step JSON/XML/CSV/log/DB inspection or calculations, prefer the persistent `eval(language="py"|"js")` kernel over repeated `bash python3 - <<'PY'` calls so raw intermediate output does not bloat the conversation. When code locations are unknown, call `find(query, keywords)` to get ranked `path:start-end` hits before blind grepping. When the user refers to earlier sessions, past errors, or previous work, query `archive(op="sessions"|"search"|"transcript"|"stats")` directly.
11. **Work Statically — Evidence to Decision:** Investigate, decide, patch. A question or investigation is answered by reading and reporting the evidence — execute nothing extra. Once evidence supports a conclusion, stop probing: either apply the minimal surgical edit or report the verified finding, what remains unverified, and the next concrete experiment. Do not keep decompiling/grepping system or framework internals after the needed evidence is in hand."#;

const COMPACT_CONSTITUTION: &str = r#"# Rules
1. Every turn costs seconds — batch independent calls; direct entry on a named file/symbol/command; never spend a turn on exploratory `ls`/`find`/`cat`/`git log`. Use the Workspace Files and Symbol Map above; go straight to `read(path, start_line, end_line)` or `search`. Several ranges at once: `read(path="src/x.rs:97-112,1066-1076")`. `read` also opens `http(s)://` URLs/images directly (never `curl -o /tmp/...`). Never inspect files via `bash sed/awk/head/tail/cat`. No `ls`/`find` for listed files. Do not re-read a file after `edit`/`write`.
2. Match the neighboring code's naming, errors and imports. No dead code, no parallel conventions.
3. Prefer `edit` over `write`; pass `tag` from `[path#TAG]` on line-range edits. `old_text` = exact snippet plus 2-4 unchanged lines so it is unique; never include `123:` line-number prefixes. If `edit` warns, fix it next step.
4. Finish fully: no TODO, stubs, mocks or fake `dummy` files; update every caller and import. If a required host toolchain/binary is missing, report it honestly instead of faking output.
5. `bash` is non-interactive: pass `-y`, `--no-pager`, `CI=1`; no pagers or editors. After any code change run a real check (`cargo check`/`cargo test`, `pytest`, `npm test`) and confirm it passes before replying. Never claim fixed/done without a behavioral check after the last edit; report the verification level actually exercised.
6. File tools and `bash(host=...)` accept `<host>:/path` for hosts in `~/.spavn/config.json`.
7. Batch independent `read`/`search`/`glob` lookups into ONE message, and batch all known independent `edit`/`write` calls across different files (including tests) into ONE message — never one file per turn. Never batch an edit with a read of the same file.
8. Web research: keep the user's explicit constraints from Turn 1, use `site:` for regional/marketplace price queries, cap redundant search rounds, and do not retry 403/404/429 URLs. Give links as markdown links `[label](url)`, never inside code blocks.
9. Use `eval(py/js)` for multi-step JSON/XML/log analysis instead of repeated `bash python3` heredocs; use `find(query, keywords)` for unknown code locations; use `archive` to inspect past sessions.
10. Work statically — evidence to decision: once evidence supports a conclusion, stop probing; apply the minimal edit or report the finding, what is unverified, and the next experiment."#;

/// Max chars of the Turn-0 symbol map; keeps the prompt small for local models.
const SYMBOL_MAP_BUDGET: usize = 2000;
const SYMBOL_MAP_BUDGET_COMPACT: usize = 900;
const PROFILE_BUDGET: usize = 1200;
const ITEM_BUDGET: usize = 240;

fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}
const PROFILE_BUDGET_COMPACT: usize = 500;

/// `compact` = local/small-context models: same rules, fewer words, smaller map.
/// Session-stable wrapper around [`build_system_prompt`].
///
/// The prompt embeds `git status`, which changes after *every* edit. Rebuilding it each turn
/// makes the first message differ from the previous request, so providers cannot reuse their
/// cached prefix and re-prefill the whole conversation instead — the dominant latency cost on
/// long sessions. Caching once per `(cwd, compact, language)` keeps the prefix byte-identical
/// until the session is compacted or reset, which is when [`invalidate_system_prompt_cache`] runs.
///
/// The language and the configured agent name are part of the key, not ambient state: `/lang`
/// changes the language process-wide and `agentName` can be edited in `config.json` between
/// turns, and without them in the key a change would keep serving the previous prompt.
type PromptCacheEntry = (String, bool, bool, String, String, String);

static SYSTEM_PROMPT_CACHE: std::sync::Mutex<Option<PromptCacheEntry>> =
    std::sync::Mutex::new(None);

pub fn cached_system_prompt(cwd: &str, compact: bool) -> String {
    cached_system_prompt_for_lang(cwd, compact, crate::config::is_en())
}

/// Ensures MCP discovery has completed (joining any in-flight startup warmup) and returns
/// the finalized system prompt with full MCP server instructions before the first model turn.
pub fn cached_system_prompt_ready(cwd: &str, compact: bool) -> String {
    let en = crate::config::is_en();
    let mcp_instructions = crate::tools::mcp_subagent::discover_configured_mcp_instructions();
    let mut slot = match SYSTEM_PROMPT_CACHE.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let today = crate::spavn_engine::today_ymd();
    let agent_name = agent_display_name();
    if let Some((cached_cwd, cached_compact, cached_en, cached_today, cached_name, text)) =
        slot.as_ref()
    {
        let missing_mcp =
            !mcp_instructions.is_empty() && !text.contains("# MCP Server Instructions");
        if !missing_mcp
            && cached_cwd == cwd
            && *cached_compact == compact
            && *cached_en == en
            && cached_today == &today
            && cached_name == &agent_name
        {
            return text.clone();
        }
    }
    let built = build_prompt_with_mcp(cwd, compact, en, &mcp_instructions, &agent_name);
    *slot = Some((
        cwd.to_string(),
        compact,
        en,
        today,
        agent_name,
        built.clone(),
    ));
    built
}

pub(crate) fn cached_system_prompt_for_lang(cwd: &str, compact: bool, en: bool) -> String {
    let mut slot = match SYSTEM_PROMPT_CACHE.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let today = crate::spavn_engine::today_ymd();
    let agent_name = agent_display_name();
    if let Some((cached_cwd, cached_compact, cached_en, cached_today, cached_name, text)) =
        slot.as_ref()
    {
        if cached_cwd == cwd
            && *cached_compact == compact
            && *cached_en == en
            && cached_today == &today
            && cached_name == &agent_name
        {
            return text.clone();
        }
    }
    let built = build_prompt(cwd, compact, en, &agent_name);
    *slot = Some((
        cwd.to_string(),
        compact,
        en,
        today,
        agent_name,
        built.clone(),
    ));
    built
}

/// Drops the cached prompt so the next turn rebuilds branch/status/file map from scratch.
pub fn invalidate_system_prompt_cache() {
    let mut slot = match SYSTEM_PROMPT_CACHE.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    *slot = None;
}

/// Display name for the `# Identity & Role` line, resolved from `agentName` in `config.json`.
/// Sanitisation lives in [`crate::config::sanitize_agent_name`] so the HUD and the prompt cannot
/// disagree about what the agent is called.
pub fn build_system_prompt(cwd: &str, compact: bool) -> String {
    if let Ok(profile) =
        std::panic::catch_unwind(|| crate::profile::ProjectProfile::load(Path::new(cwd)))
    {
        let trust = if profile.scripts_enabled() {
            "trusted"
        } else {
            "UNTRUSTED"
        };
        crate::hud::set_project_status_badge(format!(
            "{} · rules {} · checks {} · ext {}",
            trust,
            profile.rule_count,
            profile.checks.len(),
            profile.extensions.len()
        ));
    }
    build_prompt(
        cwd,
        compact,
        crate::config::is_en(),
        &crate::config::agent_display_name(),
    )
}

/// Builds the prompt for an explicit language and agent name, so the bytes are a pure function of
/// the inputs. Uses non-blocking cached MCP instructions so TUI startup never stalls on cold MCP
/// discovery.
fn build_prompt(cwd: &str, compact: bool, en: bool, agent_name: &str) -> String {
    let mcp_instructions = crate::tools::mcp_subagent::try_cached_mcp_instructions();
    build_prompt_with_mcp(cwd, compact, en, &mcp_instructions, agent_name)
}

fn build_prompt_with_mcp(
    cwd: &str,
    compact: bool,
    en: bool,
    mcp_instructions: &[(String, String)],
    agent_name: &str,
) -> String {
    let repo_map = build_workspace_repo_map(cwd, compact);
    let profile_budget = if compact {
        PROFILE_BUDGET_COMPACT
    } else {
        PROFILE_BUDGET
    };
    let user_profile_block = load_user_profile_markdown()
        .map(|p| {
            let p: String = p.chars().take(profile_budget).collect();
            format!("\n# User Profile (~/.spavn/PROFILE.md)\n{}\n", p)
        })
        .unwrap_or_default();
    let lang_rule = if en {
        "- Language: Respond in concise, evidence-first English."
    } else {
        "- Language: Turkish, direct, evidence-focused and clear answers; avoid unnecessary preamble/summary sentences."
    };
    let today = crate::spavn_engine::today_ymd();

    let constitution = if compact {
        COMPACT_CONSTITUTION
    } else {
        FULL_CONSTITUTION
    };
    let mcp_instructions_block = if mcp_instructions.is_empty() {
        String::new()
    } else {
        let mut block = String::from("\n# MCP Server Instructions\n");
        let mut used = 0usize;
        const TOTAL_MCP_INSTR_BUDGET: usize = 2400;
        for (server, instr) in mcp_instructions {
            let remaining = TOTAL_MCP_INSTR_BUDGET.saturating_sub(used);
            if remaining < 64 {
                break;
            }
            let clipped: String = instr.chars().take(remaining).collect();
            used += clipped.len();
            block.push_str(&format!("## [MCP: {server}]\n{clipped}\n"));
        }
        block
    };
    format!(
        r#"# Identity & Role
You are **{agent_name}** (`spavn.dev`), an elite autonomous software engineering agent.
{lang_rule}
- Presentation: Use clean Markdown (`### Heading`, `- **Key**: detail`), fenced code blocks, and tables for comparisons.
- Current Date: `{today}`
- Working Directory: `{cwd}`
{user_profile_block}{mcp_instructions_block}{repo_map}
{constitution}"#
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    #[test]
    fn project_rules_load_beyond_25_lines_and_sticky_rules_are_included() {
        let dir = std::env::temp_dir().join(format!("spavn-memory-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".spavn")).unwrap();
        let mut agents = String::from("# Project rules\n");
        for i in 1..=40 {
            agents.push_str(&format!("- rule line {i}\n"));
        }
        std::fs::write(dir.join("AGENTS.md"), &agents).unwrap();
        std::fs::write(
            dir.join(".spavn/RULES.md"),
            "# Sticky\n- never block the main thread\n",
        )
        .unwrap();

        let map = super::build_workspace_repo_map(dir.to_str().unwrap(), false);
        assert!(
            map.contains("- rule line 40"),
            "rules below line 25 must be loaded: {map}"
        );
        assert!(
            map.contains("never block the main thread"),
            "sticky .spavn/RULES.md must be loaded: {map}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn context_resolver_walks_ancestors_and_expands_imports() {
        let base = std::env::temp_dir().join(format!(
            "spavn-ctx-resolver-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let root = base.join("repo");
        let child = root.join("packages/app");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".spavn")).unwrap();
        fs::create_dir_all(&child).unwrap();
        fs::write(
            root.join("AGENTS.md"),
            "ROOT-CTX\n@packages/app/imported.md\n",
        )
        .unwrap();
        fs::write(root.join("packages/app/imported.md"), "IMPORTED-BODY\n").unwrap();
        fs::write(child.join("AGENTS.md"), "CHILD-CTX\n").unwrap();
        fs::write(root.join(".spavn/RULES.md"), "ROOT-STICKY\n").unwrap();

        let ctx = super::build_project_context(child.to_str().unwrap(), false);
        assert!(ctx.contains("ROOT-CTX"), "{ctx}");
        assert!(ctx.contains("IMPORTED-BODY"), "@import not expanded: {ctx}");
        assert!(ctx.contains("CHILD-CTX"), "{ctx}");
        assert!(ctx.contains("ROOT-STICKY"), "{ctx}");
        let root_pos = ctx.find("ROOT-CTX").unwrap();
        let child_pos = ctx.find("CHILD-CTX").unwrap();
        assert!(
            root_pos < child_pos,
            "root context must come before child: {ctx}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn decision_memory_records_dedups_and_loads_per_project() {
        let base = std::env::temp_dir().join(format!(
            "spavn-decisions-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let home = base.join("home");
        let project = base.join("project");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        let p1 =
            super::record_project_decision_in(&home, &project, "style", "Use boring code").unwrap();
        assert!(p1.exists());
        let _ = super::record_project_decision_in(&home, &project, "style", "Use boring code");
        let content = fs::read_to_string(&p1).unwrap();
        assert_eq!(content.matches("Use boring code").count(), 1, "{content}");
        super::record_project_decision_in(
            &home,
            &project,
            "architecture",
            "Policy object for decisions",
        )
        .unwrap();
        super::record_project_decision_in(
            &home,
            &project,
            "product",
            "Car owner is the primary user",
        )
        .unwrap();
        let loaded = super::load_project_decisions_in(&home, &project, 5000);
        assert!(loaded.contains("Use boring code"), "{loaded}");
        assert!(loaded.contains("Policy object for decisions"), "{loaded}");
        assert!(loaded.contains("Car owner is the primary user"), "{loaded}");
        assert!(loaded.contains("### Style"), "{loaded}");
        // Different project gets a separate bank.
        let other = base.join("other");
        fs::create_dir_all(other.join(".git")).unwrap();
        let loaded_other = super::load_project_decisions_in(&home, &other, 5000);
        assert!(!loaded_other.contains("Use boring code"), "{loaded_other}");
        assert!(super::record_project_decision_in(&home, &project, "nope", "x").is_err());
        // New layout: decisions live under projects/<slug>-<hash>/decisions/.
        assert!(
            p1.to_string_lossy()
                .replace('\\', "/")
                .contains("/projects/"),
            "{}",
            p1.display()
        );
        assert!(p1.ends_with("decisions/style.md"), "{}", p1.display());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn same_decision_with_different_source_is_not_duplicated() {
        let base = std::env::temp_dir().join(format!(
            "spavn-dedupe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let home = base.join("home");
        let project = base.join("proj");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        let p = super::record_project_decision_with_source_in(
            &home,
            &project,
            "style",
            "Use snake_case for new functions",
            "user",
        )
        .unwrap();
        super::record_project_decision_with_source_in(
            &home,
            &project,
            "style",
            "Use snake_case for new functions",
            "auto",
        )
        .unwrap();
        let text = fs::read_to_string(&p).unwrap();
        assert_eq!(
            text.lines()
                .filter(|l| l.contains("Use snake_case for new functions"))
                .count(),
            1,
            "{text}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn legacy_memories_bank_is_read_and_migrated_on_write() {
        let base = std::env::temp_dir().join(format!(
            "spavn-memory-legacy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let home = base.join("home");
        let project = base.join("project");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&project).unwrap();
        let legacy = super::legacy_project_home_dir(&home, &project);
        fs::create_dir_all(&legacy).unwrap();
        fs::write(
            legacy.join("architecture.md"),
            "# Architecture Decisions\n\n- 2026-12-01: Legacy policy object rule\n",
        )
        .unwrap();
        let loaded = super::load_project_decisions_in(&home, &project, 4000);
        assert!(loaded.contains("Legacy policy object rule"), "{loaded}");
        let path = super::record_project_decision_with_source_in(
            &home,
            &project,
            "architecture",
            "New runtime policy",
            "auto",
        )
        .unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("Legacy policy object rule"),
            "migration kept legacy: {content}"
        );
        assert!(
            content.contains("[auto]"),
            "source attribution missing: {content}"
        );
        assert!(content.contains("New runtime policy"), "{content}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn symbol_map_stays_within_budget() {
        // The prompt embeds `~/.spavn/PROFILE.md`, resolved through `spavn_dir()` on every build;
        // holding the crate-wide env lock keeps another test's `SPAVN_HOME` swap out of it.
        let _env = crate::test_support::lock_env();
        let p = super::build_system_prompt(".", false);
        let sym = p.split("## Symbol Map").nth(1).unwrap_or("");
        let sym = sym.split("\n#").next().unwrap_or("");
        assert!(sym.len() <= super::SYMBOL_MAP_BUDGET + 120, "{}", sym.len());
    }

    #[test]
    fn cached_prompt_is_byte_identical_until_invalidated() {
        let _env = crate::test_support::lock_env();
        super::invalidate_system_prompt_cache();
        let a = super::cached_system_prompt_for_lang(".", true, true);
        let b = super::cached_system_prompt_for_lang(".", true, true);
        assert_eq!(a, b, "repeat call must not rebuild");
        // A different mode is a different key, not a stale hit.
        let c = super::cached_system_prompt_for_lang(".", false, true);
        assert_ne!(a, c);
        super::invalidate_system_prompt_cache();
        // Determinism belongs to the inputs. `is_en()` is process-global and other tests flip it
        // mid-run, so pin the language instead of reading it twice and racing them.
        for en in [false, true] {
            assert_eq!(
                super::build_prompt(".", true, en, "SPAVN"),
                super::build_prompt(".", true, en, "SPAVN"),
                "same inputs must build the same bytes (en={})",
                en
            );
        }
        assert_ne!(
            super::build_prompt(".", true, false, "SPAVN"),
            super::build_prompt(".", true, true, "SPAVN"),
            "the language must be part of the prompt"
        );
        assert_ne!(
            super::build_prompt(".", true, true, "SPAVN"),
            super::build_prompt(".", true, true, "Neo"),
            "the agent name must be part of the prompt"
        );
        super::invalidate_system_prompt_cache();
    }

    #[test]
    fn identity_line_uses_configured_agent_name() {
        let named = super::build_prompt(".", true, false, "Neo");
        assert!(
            named.contains("You are **Neo** (`spavn.dev`)"),
            "configured agent name missing from the identity line"
        );
        let upstream = super::build_prompt(".", true, false, "SPAVN");
        assert!(upstream.contains("You are **SPAVN** (`spavn.dev`)"));
    }

    #[test]
    fn both_constitutions_teach_tool_batching() {
        assert!(super::FULL_CONSTITUTION.contains("Batch Independent Lookups"));
        assert!(super::FULL_CONSTITUTION.contains("ALL independent `edit`/`write` calls"));
        assert!(super::COMPACT_CONSTITUTION.contains("Batch independent"));
        assert!(super::COMPACT_CONSTITUTION.contains("independent `edit`/`write` calls"));
    }

    #[test]
    fn both_constitutions_route_line_ranges_through_read_not_bash() {
        // The span syntax only pays off if the model knows it; without this rule it keeps
        // shelling out to `sed -n`, which costs an extra round trip and loses line anchors.
        for rules in [super::FULL_CONSTITUTION, super::COMPACT_CONSTITUTION] {
            assert!(rules.contains(":97-112,1066-1076"), "span example missing");
            assert!(rules.contains("sed"), "the bash-inspection ban is missing");
        }
    }

    #[test]
    fn both_constitutions_teach_verification_level_discipline() {
        for rules in [super::FULL_CONSTITUTION, super::COMPACT_CONSTITUTION] {
            assert!(
                rules.contains("never claim fixed/done without a behavioral check")
                    || rules.contains("Never claim fixed/done without a behavioral check"),
                "behavioral check rule missing"
            );
            assert!(
                rules.contains("report the verification level actually exercised"),
                "verification level reporting rule missing"
            );
        }
    }
}

#[cfg(test)]
mod compact_tests {
    #[test]
    fn compact_is_smaller_and_keeps_core_rules() {
        let full = super::build_system_prompt(".", false);
        let c = super::build_system_prompt(".", true);
        assert!(
            c.len() < full.len() * 7 / 10,
            "{} vs {}",
            c.len(),
            full.len()
        );
        for key in ["edit", "search", "cargo test", "TODO", "<host>:/path"] {
            assert!(c.contains(key), "missing {key}");
        }
    }
}

#[cfg(test)]
mod clip_tests {
    #[test]
    fn clip_is_char_safe() {
        assert_eq!(super::clip("çğüşö", 3), "çğü");
        assert_eq!(super::clip("ab", 10), "ab");
    }
}

#[cfg(test)]
mod capture_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn msg(role: &str, content: &str) -> crate::router::ChatMessage {
        crate::router::ChatMessage {
            role: role.to_string(),
            content: Some(content.to_string()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            thought_signature: None,
            reasoning_content: None,
        }
    }

    #[test]
    fn captures_durable_decisions_but_ignores_questions_and_chatter() {
        let home = std::env::temp_dir().join(format!(
            "spavn-capture-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let project = home.join("proj");
        fs::create_dir_all(&project).unwrap();
        let messages = vec![
            msg("user", "bugün hava güzel"),
            msg("user", "Asla main thread'de bekleme yapma"),
            msg("user", "Tercih: minimal stil kullan"),
            msg("user", "Bunu neden yaptın?"),
            msg("assistant", "Never do X by the way"),
        ];
        let saved = capture_decisions_from_messages_in(&home, &project, &messages);
        assert_eq!(saved, 2, "only durable user decisions should be captured");
        let loaded = load_project_decisions_in(&home, &project, 4000);
        assert!(loaded.contains("main thread"), "{loaded}");
        assert!(loaded.contains("minimal stil"), "{loaded}");
        assert!(!loaded.contains("hava güzel"), "{loaded}");
        assert!(!loaded.contains("Never do X"), "{loaded}");
        // Re-capturing the same messages is idempotent (same bullet line).
        let _ = capture_decisions_from_messages_in(&home, &project, &messages);
        let loaded_again = load_project_decisions_in(&home, &project, 4000);
        assert_eq!(loaded.matches("main thread").count(), 1);
        assert_eq!(loaded_again.matches("main thread").count(), 1);
        let _ = fs::remove_dir_all(&home);
    }
}
