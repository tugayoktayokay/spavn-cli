//! Ranked behavioral code discovery tool (`find`) — inspired by omp's `find` tool.
//!
//! Takes a plain-language `query` and optional verbatim `keywords` + `path`, walks live
//! workspace files (skipping build/vendor/binary dirs), scores files and local line windows
//! by path match, declaration-line match, exact keyword density, and multi-term coverage,
//! and returns ranked `path:start-end (score) snippet` hits ready for `read`.

use crate::tools::{get_str_alias, ToolContext};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_FILES_SCANNED: usize = 1_500;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const DEFAULT_TOP_HITS: usize = 10;

fn is_ignored_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | ".venv"
            | "venv"
            | "__pycache__"
            | "dist"
            | "build"
            | ".next"
            | ".nuxt"
            | ".cache"
            | "vendor"
            | ".idea"
            | ".vscode"
    )
}

fn is_searchable_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "py"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "go"
            | "java"
            | "kt"
            | "swift"
            | "c"
            | "cc"
            | "cpp"
            | "h"
            | "hpp"
            | "rb"
            | "php"
            | "sh"
            | "bash"
            | "zsh"
            | "sql"
            | "toml"
            | "yaml"
            | "yml"
            | "json"
            | "md"
            | "html"
            | "css"
            | "scss"
    )
}

fn is_stopword(w: &str) -> bool {
    matches!(
        w,
        "the"
            | "and"
            | "for"
            | "with"
            | "that"
            | "this"
            | "from"
            | "where"
            | "when"
            | "what"
            | "how"
            | "does"
            | "into"
            | "used"
            | "code"
            | "file"
            | "files"
            | "logic"
            | "bir"
            | "için"
            | "ile"
            | "veya"
            | "nerede"
            | "nasıl"
            | "olan"
    )
}

fn tokenize_query(s: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tok in s
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
    {
        if tok.chars().count() < 2 || is_stopword(tok) {
            continue;
        }
        if seen.insert(tok.to_string()) {
            out.push(tok.to_string());
        }
    }
    out
}

fn looks_like_declaration(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("fn ")
        || t.starts_with("pub fn ")
        || t.starts_with("pub(crate) fn ")
        || t.starts_with("async fn ")
        || t.starts_with("pub async fn ")
        || t.starts_with("struct ")
        || t.starts_with("pub struct ")
        || t.starts_with("enum ")
        || t.starts_with("pub enum ")
        || t.starts_with("trait ")
        || t.starts_with("pub trait ")
        || t.starts_with("impl ")
        || t.starts_with("def ")
        || t.starts_with("async def ")
        || t.starts_with("class ")
        || t.starts_with("function ")
        || t.starts_with("export function ")
        || t.starts_with("export default ")
        || t.starts_with("export const ")
        || t.starts_with("export class ")
        || t.starts_with("interface ")
        || t.starts_with("export interface ")
        || t.starts_with("func ")
}

fn collect_files(root: &Path, out: &mut Vec<PathBuf>) {
    if out.len() >= MAX_FILES_SCANNED {
        return;
    }
    if root.is_file() {
        if is_searchable_ext(root) {
            out.push(root.to_path_buf());
        }
        return;
    }
    let Ok(rd) = fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if out.len() >= MAX_FILES_SCANNED {
            break;
        }
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if p.is_dir() {
            if !is_ignored_dir(name) && !name.starts_with('.') {
                collect_files(&p, out);
            }
        } else if is_searchable_ext(&p) {
            if let Ok(meta) = fs::metadata(&p) {
                if meta.len() <= MAX_FILE_BYTES {
                    out.push(p);
                }
            }
        }
    }
}

struct FindHit {
    rel_path: String,
    start_line: usize,
    end_line: usize,
    score: f32,
    snippet: String,
}

pub(crate) fn exec_find(ctx: &mut ToolContext, args: &Value) -> String {
    let query = get_str_alias(args, &["query", "q", "behavior", "description"]).trim();
    if query.is_empty() {
        return "find error: missing required 'query' parameter.".to_string();
    }
    let raw_path = get_str_alias(args, &["path", "dir", "scope"]);
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| (v as usize).clamp(1, 25))
        .unwrap_or(DEFAULT_TOP_HITS);

    let mut keywords: Vec<String> = args
        .get("keywords")
        .or_else(|| args.get("grep_keywords"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_lowercase())
                .filter(|s| s.chars().count() >= 2)
                .collect()
        })
        .unwrap_or_default();
    keywords.sort();
    keywords.dedup();

    let query_terms = tokenize_query(query);
    if query_terms.is_empty() && keywords.is_empty() {
        return "find error: query produced no searchable terms.".to_string();
    }

    let search_root = if raw_path.trim().is_empty() {
        ctx.effective_workspace_cwd()
    } else {
        if let Err(blocked) = ctx.enforce_path(raw_path, false, "find") {
            return blocked;
        }
        ctx.resolve_local_path(raw_path)
    };
    if !search_root.exists() {
        return format!(
            "find error: path '{}' does not exist.",
            search_root.display()
        );
    }

    let ws_root = ctx.effective_workspace_cwd();
    let mut files = Vec::new();
    collect_files(&search_root, &mut files);
    if files.is_empty() {
        return format!(
            "find: no searchable source files under {}.",
            search_root.display()
        );
    }

    let total_terms = (query_terms.len() + keywords.len()).max(1) as f32;
    let mut hits: Vec<FindHit> = Vec::new();

    for fpath in &files {
        let Ok(content) = fs::read_to_string(fpath) else {
            continue;
        };
        let rel = fpath
            .strip_prefix(&ws_root)
            .unwrap_or(fpath)
            .to_string_lossy()
            .to_string();
        let rel_low = rel.to_lowercase();
        let path_bonus: f32 = query_terms
            .iter()
            .chain(keywords.iter())
            .filter(|t| rel_low.contains(t.as_str()))
            .count() as f32
            * 1.5;

        let lines: Vec<&str> = content.lines().collect();
        if lines.is_empty() {
            continue;
        }
        // Score each line
        let mut line_scores: Vec<f32> = vec![0.0; lines.len()];
        let mut matched_terms_file: HashSet<&str> = HashSet::new();
        for (i, line) in lines.iter().enumerate() {
            let low = line.to_lowercase();
            let mut s = 0.0f32;
            for kw in &keywords {
                if low.contains(kw.as_str()) {
                    s += 3.0;
                    matched_terms_file.insert(kw.as_str());
                }
            }
            for qt in &query_terms {
                if low.contains(qt.as_str()) {
                    s += 1.5;
                    matched_terms_file.insert(qt.as_str());
                }
            }
            if s > 0.0 && looks_like_declaration(line) {
                s *= 1.6;
            }
            line_scores[i] = s;
        }

        if matched_terms_file.is_empty() && path_bonus <= 0.0 {
            continue;
        }

        // Sliding window of 18 lines to locate the densest implementing region
        let win = 18usize.min(lines.len());
        let mut cur_sum: f32 = line_scores.iter().take(win).sum();
        let mut best_sum = cur_sum;
        let mut best_start = 0usize;
        for i in win..lines.len() {
            cur_sum += line_scores[i] - line_scores[i - win];
            if cur_sum > best_sum {
                best_sum = cur_sum;
                best_start = i + 1 - win;
            }
        }

        let coverage = (matched_terms_file.len() as f32 / total_terms).min(1.0);
        let raw_score = best_sum + path_bonus + coverage * 6.0;
        if raw_score < 2.0 {
            continue;
        }
        // Normalize to intuitive 0.00..0.99 score
        let norm_score = (1.0 - (-raw_score / 14.0).exp()).clamp(0.05, 0.99);

        let end_idx = (best_start + win).min(lines.len());
        // Pick the best-scoring line inside the window as snippet anchor
        let anchor_idx = (best_start..end_idx)
            .max_by(|&a, &b| {
                line_scores[a]
                    .partial_cmp(&line_scores[b])
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .unwrap_or(best_start);
        let snippet: String = lines[anchor_idx].trim().chars().take(120).collect();

        hits.push(FindHit {
            rel_path: rel,
            start_line: best_start + 1,
            end_line: end_idx,
            score: norm_score,
            snippet,
        });
    }

    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    hits.truncate(limit);

    if hits.is_empty() {
        return format!(
            "find: no strong hits for {:?} under {} ({} files scanned).",
            query,
            search_root.display(),
            files.len()
        );
    }

    let mut out = format!(
        "find hits for {:?} ({} files scanned, top {}):\n",
        query,
        files.len(),
        hits.len()
    );
    for h in hits {
        out.push_str(&format!(
            "  {}:{}-{} ({:.2}) {}\n",
            h.rel_path, h.start_line, h.end_line, h.score, h.snippet
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spavn_engine::AgentPhase;
    use crate::tools::AccessMode;
    use serde_json::json;

    #[test]
    fn find_ranks_implementing_file_and_declaration_window_first() {
        let ws = std::env::temp_dir().join(format!("spavn-find-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&ws);
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(
            ws.join("src/auth_retry.rs"),
            "pub fn retry_oauth_token_refresh(max_attempts: usize) -> bool {\n    // exponential backoff for oauth refresh\n    max_attempts > 0\n}\n",
        )
        .unwrap();
        fs::write(
            ws.join("src/other.rs"),
            "pub fn unrelated_helper() -> usize {\n    42\n}\n",
        )
        .unwrap();

        let mut ctx = ToolContext::new(
            AccessMode::Sovereign,
            "local".to_string(),
            ws.clone(),
            AgentPhase::Code,
        );
        let res = exec_find(
            &mut ctx,
            &json!({
                "query": "oauth token refresh exponential backoff",
                "keywords": ["retry_oauth_token_refresh"]
            }),
        );
        assert!(res.contains("src/auth_retry.rs:1-"), "res: {res}");
        assert!(!res.contains("src/other.rs"), "res: {res}");

        let _ = fs::remove_dir_all(&ws);
    }
}
