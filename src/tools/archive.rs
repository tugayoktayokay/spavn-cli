//! Read-only session archive tool (`archive`) — inspired by omp's `archive` namespace.
//!
//! Lets SPAVN inspect its own `~/.spavn/sessions/*.jsonl` history without shelling out:
//! - `sessions`: list recent sessions (newest first) with model, message count, and prompt previews
//! - `search`: full-text search across past sessions with matched snippets
//! - `transcript`: turn-by-turn compact transcript of one session (folding tool runs within a char budget)
//! - `stats`: tool call counts and error rates across recent sessions

use crate::config::spavn_dir;
use crate::tools::get_str_alias;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const DEFAULT_SESSIONS_LIMIT: usize = 15;
const MAX_SESSIONS_LIMIT: usize = 100;
const DEFAULT_TRANSCRIPT_BUDGET: usize = 6_000;
const MAX_TRANSCRIPT_BUDGET: usize = 40_000;

struct SessionFileMeta {
    id: String,
    path: PathBuf,
    mtime: SystemTime,
    size: u64,
    model: String,
}

fn sessions_dir() -> PathBuf {
    spavn_dir().join("sessions")
}

fn list_session_files_in(dir: &Path) -> Vec<SessionFileMeta> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.ends_with(".jsonl") {
            continue;
        }
        let id = fname.trim_end_matches(".jsonl").to_string();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let model_path = dir.join(format!("{}.model", id));
        let last_model = fs::read_to_string(model_path)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        // A session that switched models mid-way shows every model in order (`a → b`), not just
        // the last one — otherwise half a session's actions get attributed to the wrong model.
        let history: Vec<String> = crate::session::load_session_model_history(&p)
            .into_iter()
            .map(|(_, m)| m)
            .collect();
        let model = if history.len() > 1 {
            history.join(" → ")
        } else if last_model.is_empty() {
            history.into_iter().next().unwrap_or_default()
        } else {
            last_model
        };
        out.push(SessionFileMeta {
            id,
            path: p,
            mtime,
            size: meta.len(),
            model,
        });
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.mtime));
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{}…", head)
    } else {
        head
    }
}

fn strip_artifacts_prefix(s: &str) -> &str {
    let mut cur = s.trim();
    if let Some(start) = cur.find("<spavn_knowledge_artifacts>") {
        if let Some(end) = cur[start..].find("</spavn_knowledge_artifacts>") {
            let after = &cur[start + end + "</spavn_knowledge_artifacts>".len()..];
            cur = after.trim();
        }
    }
    cur
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_jsonl_records(path: &Path) -> Vec<Value> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

fn looks_like_tool_error(content: &str) -> bool {
    let head: String = content.chars().take(220).collect::<String>().to_lowercase();
    let tail: String = content
        .chars()
        .rev()
        .take(80)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>()
        .to_lowercase();
    head.contains("error")
        || head.contains("failed")
        || head.contains("blocked by spavn")
        || head.contains("no such file")
        || head.contains("traceback")
        || head.contains("fs_stale_tag")
        || tail.contains("(exit code ")
}

fn format_age(mtime: SystemTime) -> String {
    let Ok(dur) = SystemTime::now().duration_since(mtime) else {
        return "now".to_string();
    };
    let secs = dur.as_secs();
    if secs < 60 {
        format!("{}s ago", secs)
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

pub(crate) fn exec_archive_in(dir: &Path, args: &Value) -> String {
    let op = get_str_alias(args, &["op", "action", "command"]);
    let op = if op.is_empty() { "sessions" } else { op };
    let query = get_str_alias(args, &["query", "q", "pattern"]);
    let session_id = get_str_alias(args, &["session_id", "session", "id"]);
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| (v as usize).clamp(1, MAX_SESSIONS_LIMIT))
        .unwrap_or(DEFAULT_SESSIONS_LIMIT);
    let budget = args
        .get("budget")
        .and_then(|v| v.as_u64())
        .map(|v| (v as usize).clamp(500, MAX_TRANSCRIPT_BUDGET))
        .unwrap_or(DEFAULT_TRANSCRIPT_BUDGET);

    match op {
        "sessions" | "list" => op_sessions(dir, query, limit),
        "search" | "grep" => op_search(dir, query, limit),
        "transcript" | "read" | "show" => op_transcript(dir, session_id, budget, args),
        "stats" => op_stats(dir, limit),
        other => format!(
            "archive error: unknown op '{}'. Valid ops: sessions, search, transcript, stats.",
            other
        ),
    }
}

pub(crate) fn exec_archive(args: &Value) -> String {
    exec_archive_in(&sessions_dir(), args)
}

fn op_sessions(dir: &Path, query: &str, limit: usize) -> String {
    let files = list_session_files_in(dir);
    if files.is_empty() {
        return format!("No saved SPAVN sessions found in {}.", dir.display());
    }
    let q_low = query.trim().to_lowercase();
    let mut lines = Vec::new();
    let mut matched = 0usize;
    for sf in &files {
        if matched >= limit {
            break;
        }
        let recs = parse_jsonl_records(&sf.path);
        if recs.is_empty() {
            continue;
        }
        let mut first_user = String::new();
        let mut last_user = String::new();
        let mut user_turns = 0usize;
        let mut tool_calls = 0usize;
        let mut all_text_for_filter = String::new();
        for r in &recs {
            let role = r.get("role").and_then(|v| v.as_str()).unwrap_or("");
            if role == "user" {
                let raw = r.get("content").and_then(|v| v.as_str()).unwrap_or("");
                let clean = collapse_ws(strip_artifacts_prefix(raw));
                if !clean.is_empty() {
                    user_turns += 1;
                    if first_user.is_empty() {
                        first_user = clean.clone();
                    }
                    last_user = clean;
                }
            } else if role == "assistant" {
                if let Some(arr) = r.get("tool_calls").and_then(|v| v.as_array()) {
                    tool_calls += arr.len();
                }
            }
            if !q_low.is_empty() {
                if let Some(c) = r.get("content").and_then(|v| v.as_str()) {
                    if all_text_for_filter.len() < 32_000 {
                        all_text_for_filter.push_str(c);
                        all_text_for_filter.push('\n');
                    }
                }
            }
        }
        if !q_low.is_empty()
            && !all_text_for_filter.to_lowercase().contains(&q_low)
            && !sf.id.to_lowercase().contains(&q_low)
            && !sf.model.to_lowercase().contains(&q_low)
        {
            continue;
        }
        matched += 1;
        let model_label = if sf.model.is_empty() {
            "unknown"
        } else {
            sf.model.as_str()
        };
        let preview = if !last_user.is_empty() && last_user != first_user {
            format!(
                "first: {} | last: {}",
                truncate_chars(&first_user, 70),
                truncate_chars(&last_user, 70)
            )
        } else {
            truncate_chars(&first_user, 120)
        };
        lines.push(format!(
            "- {} | {} | model={} | msgs={} turns={} tools={} size={}KB\n  {}",
            sf.id,
            format_age(sf.mtime),
            model_label,
            recs.len(),
            user_turns,
            tool_calls,
            (sf.size / 1024).max(1),
            preview
        ));
    }
    if lines.is_empty() {
        return format!("No sessions matched query {:?}.", query);
    }
    format!(
        "SPAVN Sessions ({} shown of {} total):\n{}",
        lines.len(),
        files.len(),
        lines.join("\n")
    )
}

fn op_search(dir: &Path, query: &str, limit: usize) -> String {
    let q = query.trim();
    if q.is_empty() {
        return "archive search error: missing required 'query' parameter.".to_string();
    }
    let terms: Vec<String> = q
        .to_lowercase()
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    let files = list_session_files_in(dir);
    let mut hits = Vec::new();
    for sf in files.iter().take(60) {
        if hits.len() >= limit {
            break;
        }
        let recs = parse_jsonl_records(&sf.path);
        for (idx, r) in recs.iter().enumerate() {
            if hits.len() >= limit {
                break;
            }
            let role = r.get("role").and_then(|v| v.as_str()).unwrap_or("");
            if role == "system" {
                continue;
            }
            let content = r.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if content.is_empty() {
                continue;
            }
            let low = content.to_lowercase();
            if terms.iter().all(|t| low.contains(t.as_str())) {
                // Map the first term back to a byte offset in `content` directly (Unicode
                // `to_lowercase()` can expand chars like 'İ' from 2 to 3 bytes, shifting offsets).
                let pos = find_case_insensitive_byte_pos(content, &terms[0]).unwrap_or(0);
                let byte_start = floor_char_boundary(content, pos.saturating_sub(60));
                let byte_end =
                    ceil_char_boundary(content, pos.saturating_add(160).min(content.len()))
                        .max(byte_start);
                let snippet = collapse_ws(&content[byte_start..byte_end]);
                let name_suffix = r
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|n| format!("({})", n))
                    .unwrap_or_default();
                hits.push(format!(
                    "- {} #{} [{}{}] ({}): …{}…",
                    sf.id,
                    idx,
                    role,
                    name_suffix,
                    format_age(sf.mtime),
                    truncate_chars(&snippet, 190)
                ));
            }
        }
    }
    if hits.is_empty() {
        return format!("No archive matches for {:?}.", q);
    }
    format!(
        "Archive search hits for {:?} ({} matches):\n{}",
        q,
        hits.len(),
        hits.join("\n")
    )
}

fn find_case_insensitive_byte_pos(haystack: &str, needle_lower: &str) -> Option<usize> {
    if needle_lower.is_empty() {
        return Some(0);
    }
    if needle_lower.is_ascii() {
        if let Some(pos) = haystack.to_ascii_lowercase().find(needle_lower) {
            return Some(pos);
        }
    }
    // Unicode fallback: track the original `haystack` byte offset for each lowered char
    // so byte indices never drift when `to_lowercase()` changes UTF-8 length (e.g. 'İ').
    let mut lowered = String::with_capacity(haystack.len());
    let mut byte_map: Vec<usize> = Vec::with_capacity(haystack.len());
    for (orig_idx, ch) in haystack.char_indices() {
        for lc in ch.to_lowercase() {
            let start = lowered.len();
            lowered.push(lc);
            for _ in start..lowered.len() {
                byte_map.push(orig_idx);
            }
        }
    }
    let pos = lowered.find(needle_lower)?;
    byte_map.get(pos).copied()
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn op_transcript(dir: &Path, session_id: &str, budget: usize, args: &Value) -> String {
    let files = list_session_files_in(dir);
    if files.is_empty() {
        return format!("No saved SPAVN sessions found in {}.", dir.display());
    }
    let chosen = if session_id.trim().is_empty() {
        files.first()
    } else {
        let needle = session_id.trim();
        files
            .iter()
            .find(|f| f.id == needle || f.id.starts_with(needle) || f.id.contains(needle))
    };
    let Some(sf) = chosen else {
        return format!(
            "archive transcript error: session '{}' not found.",
            session_id
        );
    };

    let recs = parse_jsonl_records(&sf.path);
    let last_n = args
        .get("last_turns")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);

    // Group into turns anchored at each `user` record
    let mut turns: Vec<Vec<&Value>> = Vec::new();
    let mut cur: Vec<&Value> = Vec::new();
    for r in &recs {
        let role = r.get("role").and_then(|v| v.as_str()).unwrap_or("");
        if role == "system" {
            continue;
        }
        if role == "user" && !cur.is_empty() {
            turns.push(cur);
            cur = Vec::new();
        }
        cur.push(r);
    }
    if !cur.is_empty() {
        turns.push(cur);
    }

    let total_turns = turns.len();
    let start_turn_idx = if let Some(n) = last_n {
        total_turns.saturating_sub(n.max(1))
    } else {
        0
    };

    let mut rendered_turns: Vec<String> = Vec::new();
    for (ti, turn) in turns.iter().enumerate().skip(start_turn_idx) {
        let mut block = format!("=== Turn #{} ===\n", ti + 1);
        let mut folded_tools: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        let flush_tools = |out: &mut String, map: &mut BTreeMap<String, (usize, usize)>| {
            if map.is_empty() {
                return;
            }
            let parts: Vec<String> = map
                .iter()
                .map(|(name, (cnt, errs))| {
                    if *errs > 0 {
                        format!("{} ×{} ({} err)", name, cnt, errs)
                    } else if *cnt > 1 {
                        format!("{} ×{}", name, cnt)
                    } else {
                        name.clone()
                    }
                })
                .collect();
            out.push_str(&format!("  [tools: {}]\n", parts.join(", ")));
            map.clear();
        };

        for r in turn {
            let role = r.get("role").and_then(|v| v.as_str()).unwrap_or("");
            let content = r.get("content").and_then(|v| v.as_str()).unwrap_or("");
            match role {
                "user" => {
                    flush_tools(&mut block, &mut folded_tools);
                    let clean = collapse_ws(strip_artifacts_prefix(content));
                    block.push_str(&format!("USER: {}\n", truncate_chars(&clean, 400)));
                }
                "assistant" => {
                    if let Some(tcs) = r.get("tool_calls").and_then(|v| v.as_array()) {
                        for tc in tcs {
                            let name = tc
                                .get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|n| n.as_str())
                                .unwrap_or("tool")
                                .to_string();
                            let entry = folded_tools.entry(name).or_insert((0, 0));
                            entry.0 += 1;
                        }
                    }
                    let clean = collapse_ws(content);
                    if !clean.is_empty() {
                        flush_tools(&mut block, &mut folded_tools);
                        block.push_str(&format!("ASST: {}\n", truncate_chars(&clean, 500)));
                    }
                }
                "tool" => {
                    let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                    if looks_like_tool_error(content) {
                        let entry = folded_tools.entry(name.to_string()).or_insert((0, 0));
                        entry.1 += 1;
                    }
                }
                _ => {}
            }
        }
        flush_tools(&mut block, &mut folded_tools);
        rendered_turns.push(block);
    }

    // Fit within budget by keeping newest turns (plus turn 1 if room)
    let header = format!(
        "Transcript: {} | model={} | {} | turns={}\n",
        sf.id,
        if sf.model.is_empty() {
            "unknown"
        } else {
            &sf.model
        },
        format_age(sf.mtime),
        total_turns
    );
    let mut kept = Vec::new();
    let mut used = header.len();
    for block in rendered_turns.iter().rev() {
        if used + block.len() > budget && !kept.is_empty() {
            break;
        }
        used += block.len();
        kept.push(block.as_str());
    }
    kept.reverse();
    let omitted = rendered_turns.len().saturating_sub(kept.len());
    let mut out = header;
    if omitted > 0 {
        out.push_str(&format!(
            "[… {} earlier turn(s) omitted to fit {} char budget]\n",
            omitted, budget
        ));
    }
    for b in kept {
        out.push_str(b);
    }
    out
}

fn op_stats(dir: &Path, limit: usize) -> String {
    let files = list_session_files_in(dir);
    if files.is_empty() {
        return format!("No saved SPAVN sessions found in {}.", dir.display());
    }
    let mut tool_calls: HashMap<String, usize> = HashMap::new();
    let mut tool_errors: HashMap<String, usize> = HashMap::new();
    let mut auto_compacts = 0usize;
    let mut semantic_compacts = 0usize;
    let mut artifact_injections = 0usize;
    let scanned = files.len().min(limit);

    for sf in files.iter().take(scanned) {
        let recs = parse_jsonl_records(&sf.path);
        for r in &recs {
            let role = r.get("role").and_then(|v| v.as_str()).unwrap_or("");
            let content = r.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if role == "user" {
                if content.contains("[SPAVN Auto-Compact") {
                    auto_compacts += 1;
                }
                if content.contains("[SPAVN Semantic Context Handoff") {
                    semantic_compacts += 1;
                }
                if content.contains("<spavn_knowledge_artifacts>") {
                    artifact_injections += 1;
                }
            } else if role == "assistant" {
                if let Some(arr) = r.get("tool_calls").and_then(|v| v.as_array()) {
                    for tc in arr {
                        let name = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|n| n.as_str())
                            .unwrap_or("tool")
                            .to_string();
                        *tool_calls.entry(name).or_insert(0) += 1;
                    }
                }
            } else if role == "tool" && looks_like_tool_error(content) {
                let name = r
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool")
                    .to_string();
                *tool_errors.entry(name).or_insert(0) += 1;
            }
        }
    }

    let mut rows: Vec<(String, usize, usize)> = tool_calls
        .into_iter()
        .map(|(k, v)| {
            let e = *tool_errors.get(&k).unwrap_or(&0);
            (k, v, e)
        })
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut out = format!("SPAVN Archive Stats (newest {} sessions):\n", scanned);
    for (name, calls, errs) in rows.iter().take(20) {
        let pct = if *calls > 0 {
            (*errs as f64 * 100.0) / (*calls as f64)
        } else {
            0.0
        };
        out.push_str(&format!(
            "  {:<28} calls={:<4} errs={:<3} ({:.1}%)\n",
            name, calls, errs, pct
        ));
    }
    out.push_str(&format!(
        "Harness events: semantic_compacts={}, fallback_compacts={}, artifact_injections={}",
        semantic_compacts, auto_compacts, artifact_injections
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn archive_sessions_search_transcript_and_stats_work_end_to_end() {
        let td = std::env::temp_dir().join(format!("spavn-archive-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();

        let s1 = td.join("session-1001.jsonl");
        fs::write(td.join("session-1001.model"), "gemini-4-neon-medium").unwrap();
        let records = [
            json!({"role": "system", "content": "You are SPAVN"}),
            json!({"role": "user", "content": "<spavn_knowledge_artifacts>\nold\n</spavn_knowledge_artifacts>\n\nFix header promotion in solid_client.py"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"function": {"name": "read", "arguments": "{}"}}, {"function": {"name": "edit", "arguments": "{}"}}]}),
            json!({"role": "tool", "name": "read", "content": "[solid_client.py#1234]\n1: def foo(): pass"}),
            json!({"role": "tool", "name": "edit", "content": "Read error: No such file"}),
            json!({"role": "assistant", "content": "Fixed multi-band CTD header inheritance."}),
        ];
        let body = records
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&s1, body).unwrap();

        let listed = exec_archive_in(&td, &json!({"op": "sessions"}));
        assert!(listed.contains("session-1001"), "listed: {listed}");
        assert!(listed.contains("gemini-4-neon-medium"), "listed: {listed}");
        assert!(listed.contains("Fix header promotion"), "listed: {listed}");

        let found = exec_archive_in(&td, &json!({"op": "search", "query": "multi-band header"}));
        assert!(found.contains("session-1001"), "found: {found}");
        assert!(found.contains("multi-band CTD header"), "found: {found}");

        let tr = exec_archive_in(
            &td,
            &json!({"op": "transcript", "session_id": "session-1001"}),
        );
        assert!(tr.contains("Turn #1"), "tr: {tr}");
        assert!(tr.contains("edit ×1 (1 err)"), "tr: {tr}");
        assert!(tr.contains("Fixed multi-band CTD header"), "tr: {tr}");

        let st = exec_archive_in(&td, &json!({"op": "stats"}));
        assert!(st.contains("read"), "st: {st}");
        assert!(st.contains("artifact_injections=1"), "st: {st}");

        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn archive_search_handles_turkish_capital_i_and_em_dash_offsets() {
        let td =
            std::env::temp_dir().join(format!("spavn-archive-unicode-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();

        let prefix = "İstanbul — ".repeat(80);
        let msg = format!("{prefix}hedef_anahtar_kelime — sonuç");
        let s1 = td.join("session-unicode.jsonl");
        let body = serde_json::to_string(&json!({"role": "user", "content": msg})).unwrap();
        fs::write(&s1, body).unwrap();

        let found = exec_archive_in(
            &td,
            &json!({"op": "search", "query": "hedef_anahtar_kelime"}),
        );
        assert!(
            found.contains("hedef_anahtar_kelime"),
            "snippet should stay centered on original offset despite 'İ' expansion: {found}"
        );

        let _ = fs::remove_dir_all(&td);
    }
}
