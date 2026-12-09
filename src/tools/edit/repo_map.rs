use super::super::*;
use super::verify::is_test_or_fixture_path;

pub(crate) fn find_project_manifest_dir(file_path: &Path, manifest_name: &str) -> Option<PathBuf> {
    let start_dir = if file_path.is_dir() {
        file_path.to_path_buf()
    } else {
        file_path
            .parent()
            .map(|p| p.to_path_buf())
            .or_else(|| std::env::current_dir().ok())?
    };
    let mut cur = start_dir.as_path();
    for _ in 0..5 {
        if cur.join(manifest_name).is_file() {
            return Some(cur.to_path_buf());
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent,
            _ => break,
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join(manifest_name).is_file() {
            return Some(cwd);
        }
    }
    None
}

/// Parses module paths from a `go.work` file content.
/// Handles single-line directives (`use ./foo`, `use "bar"`),
/// block directives (`use (\n  ./foo\n  ./bar\n)`),
/// quoted strings, and inline/whole-line comments (`// ...`).
pub fn parse_go_work_modules(content: &str) -> Vec<String> {
    let mut modules = Vec::new();
    let mut in_use_block = false;

    for raw_line in content.lines() {
        let line = strip_go_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        if in_use_block {
            if let Some(close_idx) = line.find(')') {
                let inside = line[..close_idx].trim();
                for token in split_go_work_tokens(inside) {
                    if !token.is_empty() {
                        modules.push(token);
                    }
                }
                in_use_block = false;
            } else {
                for token in split_go_work_tokens(line) {
                    if !token.is_empty() {
                        modules.push(token);
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("use") {
            let rest = rest.trim();
            if let Some(inner) = rest.strip_prefix('(') {
                in_use_block = true;
                let inside_paren = inner.trim();
                if let Some(close_idx) = inside_paren.find(')') {
                    let before_close = inside_paren[..close_idx].trim();
                    for token in split_go_work_tokens(before_close) {
                        if !token.is_empty() {
                            modules.push(token);
                        }
                    }
                    in_use_block = false;
                } else {
                    for token in split_go_work_tokens(inside_paren) {
                        if !token.is_empty() {
                            modules.push(token);
                        }
                    }
                }
            } else if !rest.is_empty() {
                for token in split_go_work_tokens(rest) {
                    if !token.is_empty() {
                        modules.push(token);
                    }
                }
            }
        }
    }
    modules
}

fn strip_go_comment(s: &str) -> &str {
    let mut in_quote = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quote = !in_quote;
        } else if !in_quote && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            return &s[..i];
        }
        i += 1;
    }
    s
}

fn split_go_work_tokens(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;

    for ch in s.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch.is_whitespace() && !in_quotes {
            if !cur.is_empty() {
                tokens.push(cur.clone());
                cur.clear();
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Scores and ranks candidate source files by graph centrality (cross-file import/module
/// references), git recency/dirty status, and entry-point role so the bounded Repo Map budget
/// always prioritizes the most important and active files over arbitrary alphabetical order.
fn rank_project_files_by_importance(root: &Path, files: &mut [PathBuf]) {
    if files.len() <= 1 {
        return;
    }
    let mut git_scores: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    if let Ok(out) = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(root)
        .output()
    {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Some(raw_rel) = line.get(3..).map(str::trim) {
                    let target = raw_rel
                        .split_once(" -> ")
                        .map(|(_, dst)| dst.trim())
                        .unwrap_or(raw_rel)
                        .trim_matches('"');
                    if !target.is_empty() {
                        *git_scores.entry(target.to_string()).or_insert(0) += 25;
                    }
                }
            }
        }
    }
    if let Ok(out) = Command::new("git")
        .args(["log", "-n", "20", "--name-only", "--pretty=format:"])
        .current_dir(root)
        .output()
    {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let rel = line.trim();
                if !rel.is_empty() {
                    *git_scores.entry(rel.to_string()).or_insert(0) += 3;
                }
            }
        }
    }

    // Read lightweight headers (first 4KB) once to count cross-file module/import references.
    let contents: Vec<(String, String)> = files
        .iter()
        .map(|f| {
            let rel = f
                .strip_prefix(root)
                .unwrap_or(f)
                .to_string_lossy()
                .replace('\\', "/");
            let head = fs::read_to_string(f)
                .map(|s| s.chars().take(4096).collect::<String>())
                .unwrap_or_default();
            (rel, head)
        })
        .collect();

    let mut scores: std::collections::HashMap<PathBuf, usize> =
        std::collections::HashMap::with_capacity(files.len());
    for (idx, f) in files.iter().enumerate() {
        let rel = &contents[idx].0;
        let mut score = git_scores.get(rel).copied().unwrap_or(0);
        let stem = f
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if matches!(
            stem.as_str(),
            "main" | "lib" | "mod" | "index" | "app" | "turn" | "harness"
        ) {
            score += 8;
        }
        if is_test_or_fixture_path(f) {
            score = score.saturating_sub(6);
        }
        if stem.len() >= 3 && !matches!(stem.as_str(), "mod" | "lib" | "main" | "index") {
            let mut ref_count = 0usize;
            for (other_idx, (_, other_head)) in contents.iter().enumerate() {
                if other_idx != idx && other_head.contains(&stem) {
                    ref_count += 1;
                }
            }
            score += ref_count * 4;
        }
        scores.insert(f.clone(), score);
    }

    files.sort_by(|a, b| {
        let sa = scores.get(a).copied().unwrap_or(0);
        let sb = scores.get(b).copied().unwrap_or(0);
        sb.cmp(&sa).then_with(|| a.cmp(b))
    });
}

pub fn build_live_project_signatures(cwd: &str) -> String {
    let root = expand_tilde(cwd);
    if !root.is_dir() {
        return String::new();
    }
    let mut files: Vec<PathBuf> = Vec::new();
    fn collect_src_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 4 || out.len() >= 300 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if out.len() >= 300 {
                break;
            }
            let p = entry.path();
            let fname = entry.file_name();
            let name = fname.to_string_lossy();
            if name.starts_with('.')
                || matches!(
                    name.as_ref(),
                    "target" | "node_modules" | "dist" | "build" | "vendor" | "__pycache__"
                )
            {
                continue;
            }
            if p.is_dir() {
                collect_src_files(&p, depth + 1, out);
            } else if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                if matches!(ext, "rs" | "ts" | "tsx" | "py" | "go" | "js") {
                    out.push(p);
                }
            }
        }
    }
    collect_src_files(&root, 0, &mut files);
    rank_project_files_by_importance(&root, &mut files);
    let mut summary = String::new();
    let mut total_sigs = 0usize;
    for f in files {
        if total_sigs >= 65 || summary.len() >= 2400 {
            break;
        }
        let Ok(text) = fs::read_to_string(&f) else {
            continue;
        };
        let rel = f
            .strip_prefix(&root)
            .unwrap_or(&f)
            .to_string_lossy()
            .to_string();
        let mut file_sigs = Vec::new();
        for (idx, line) in text.lines().enumerate() {
            if is_structural_outline_line(line) {
                let clean = line.trim().trim_end_matches('{').trim();
                file_sigs.push(format!("  L{}: {}", idx + 1, clean));
                total_sigs += 1;
                if file_sigs.len() >= 12 || total_sigs >= 65 {
                    break;
                }
            }
        }
        if !file_sigs.is_empty() {
            summary.push_str(&format!("{}:\n{}\n", rel, file_sigs.join("\n")));
        }
    }
    summary
}
