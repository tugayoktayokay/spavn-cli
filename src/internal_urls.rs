//! Internal URL protocol router for `read` and `write`.
//!
//! Ported from OMP's `internal-urls/` layer:
//! - `git://` (overview), `git://status`, `git://log[/rev]?limit=N&path=P&grep=G`,
//!   `git://diff[/staged|/unstaged|<rev>|<a..b>]?stat=1&path=P`, `git://commit/<rev>`,
//!   `git://branch[/<name>]`, `git://tag[/<name>]`
//! - `pr://` / `pr://<N>` / `pr://<N>/diff` / `pr://<owner>/<repo>/<N>` (via `gh`)
//! - `issue://` / `issue://<N>` / `issue://<owner>/<repo>/<N>` (via `gh`)
//! - `skill://` / `skill://<name>`
//! - `session://` / `session://<id>` & `history://` / `history://<id>`
//! - `local://` / `local://<name>` (readable & writable shared scratchpad under `~/.spavn/local/`)
//! - `proc://` / `proc://<id>` (background jobs status; `write proc://<id>/kill` stops job)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_INTERNAL_BYTES: usize = 64 * 1024;

pub fn is_internal_url(raw: &str) -> bool {
    let s = raw.trim();
    const SCHEMES: &[&str] = &[
        "git://",
        "pr://",
        "issue://",
        "skill://",
        "session://",
        "history://",
        "local://",
        "proc://",
    ];
    SCHEMES.iter().any(|p| s.starts_with(p))
}

fn split_scheme_path_query(raw: &str) -> Option<(&str, &str, HashMap<String, String>)> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let (path_part, query_part) = match rest.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (rest, None),
    };
    let mut query = HashMap::new();
    if let Some(q) = query_part {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, "1"));
            query.insert(k.to_string(), percent_decode(v));
        }
    }
    Some((scheme, path_part.trim_matches('/'), query))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... [truncated at {} bytes; use start_line/end_line or narrower path]",
        &s[..end],
        max_bytes
    )
}

fn slice_lines(text: &str, start_line: Option<usize>, end_line: Option<usize>) -> String {
    if start_line.is_none() && end_line.is_none() {
        return truncate_utf8(text, MAX_INTERNAL_BYTES);
    }
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let s = start_line.unwrap_or(1).max(1);
    let e = end_line.unwrap_or(total).min(total);
    if s > total || s > e {
        return format!("(no lines in range {}-{} of {})", s, e, total);
    }
    let mut out = String::new();
    for (idx, line) in lines[s - 1..e].iter().enumerate() {
        out.push_str(&format!("{:>4}: {}\n", s + idx, line));
    }
    truncate_utf8(&out, MAX_INTERNAL_BYTES)
}

fn run_cmd(cwd: &Path, bin: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("{bin} failed to launch: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let msg = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            stdout.trim().to_string()
        };
        Err(format!("{bin} error: {msg}"))
    }
}

fn resolve_git(cwd: &Path, path: &str, query: &HashMap<String, String>) -> Result<String, String> {
    if path.is_empty() {
        let branch = run_cmd(cwd, "git", &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_else(|_| "(detached)".to_string());
        let head = run_cmd(cwd, "git", &["log", "-1", "--oneline"])
            .unwrap_or_else(|_| "(no commits)".to_string());
        let status = run_cmd(cwd, "git", &["status", "--short"]).unwrap_or_default();
        let dirty_count = status.lines().filter(|l| !l.trim().is_empty()).count();
        let recent = run_cmd(cwd, "git", &["log", "-10", "--oneline"]).unwrap_or_default();
        let mut out = format!(
            "git:// overview\n  branch: {}\n  HEAD:   {}\n  dirty:  {} file(s)\n",
            branch.trim(),
            head.trim(),
            dirty_count
        );
        if dirty_count > 0 {
            out.push_str("\nWorking tree:\n");
            for l in status.lines().take(30) {
                out.push_str("  ");
                out.push_str(l);
                out.push('\n');
            }
        }
        if !recent.trim().is_empty() {
            out.push_str("\nRecent commits:\n");
            for l in recent.lines() {
                out.push_str("  ");
                out.push_str(l);
                out.push('\n');
            }
        }
        return Ok(out);
    }

    let (head, tail) = match path.split_once('/') {
        Some((h, t)) => (h, t),
        None => (path, ""),
    };

    match head {
        "status" => run_cmd(cwd, "git", &["status", "--short", "--branch"]),
        "log" => {
            let limit = query
                .get("limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(20)
                .clamp(1, 200)
                .to_string();
            let mut args: Vec<String> = vec![
                "log".to_string(),
                format!("-n{limit}"),
                "--oneline".to_string(),
            ];
            if let Some(g) = query.get("grep").filter(|s| !s.is_empty()) {
                args.push(format!("--grep={g}"));
            }
            if !tail.is_empty() {
                args.push(tail.to_string());
            }
            if let Some(p) = query.get("path").filter(|s| !s.is_empty()) {
                args.push("--".to_string());
                args.push(p.clone());
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run_cmd(cwd, "git", &refs)
        }
        "diff" => {
            let mut args: Vec<String> = vec!["diff".to_string()];
            if query.get("stat").map(String::as_str) == Some("1") {
                args.push("--stat".to_string());
            }
            match tail {
                "" | "unstaged" => {}
                "staged" | "cached" => args.push("--staged".to_string()),
                rev => args.push(rev.to_string()),
            }
            if let Some(p) = query.get("path").filter(|s| !s.is_empty()) {
                args.push("--".to_string());
                args.push(p.clone());
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = run_cmd(cwd, "git", &refs)?;
            if out.trim().is_empty() {
                Ok("(empty diff)".to_string())
            } else {
                Ok(out)
            }
        }
        "commit" => {
            let rev = if tail.is_empty() { "HEAD" } else { tail };
            let mut args: Vec<String> = vec!["show".to_string()];
            if query.get("stat").map(String::as_str) == Some("1") {
                args.push("--stat".to_string());
            }
            args.push(rev.to_string());
            if let Some(p) = query.get("path").filter(|s| !s.is_empty()) {
                args.push("--".to_string());
                args.push(p.clone());
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run_cmd(cwd, "git", &refs)
        }
        "branch" => {
            if tail.is_empty() {
                run_cmd(cwd, "git", &["branch", "-vv"])
            } else {
                run_cmd(cwd, "git", &["log", "-10", "--oneline", tail])
            }
        }
        "tag" => {
            if tail.is_empty() {
                run_cmd(cwd, "git", &["tag", "-l", "--sort=-creatordate"])
            } else {
                run_cmd(cwd, "git", &["show", "--stat", tail])
            }
        }
        other => Err(format!(
            "Unsupported git:// endpoint `{other}`. Use git://, git://status, git://log, git://diff, git://commit/<rev>, git://branch, or git://tag."
        )),
    }
}

fn resolve_gh_entity(cwd: &Path, kind: &str, path: &str) -> Result<String, String> {
    if path.is_empty() {
        return run_cmd(cwd, "gh", &[kind, "list", "--limit", "15"]);
    }
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if kind == "pr" && parts.last().copied() == Some("diff") {
        let target_parts = &parts[..parts.len() - 1];
        return match target_parts {
            [num] => run_cmd(cwd, "gh", &["pr", "diff", num]),
            [owner, repo, num] => {
                let slug = format!("{owner}/{repo}");
                run_cmd(cwd, "gh", &["pr", "diff", num, "-R", &slug])
            }
            _ => Err(
                "Invalid pr:// diff URL. Use pr://<N>/diff or pr://<owner>/<repo>/<N>/diff."
                    .to_string(),
            ),
        };
    }
    match parts.as_slice() {
        [num] => run_cmd(cwd, "gh", &[kind, "view", num]),
        [owner, repo, num] => {
            let slug = format!("{owner}/{repo}");
            run_cmd(cwd, "gh", &[kind, "view", num, "-R", &slug])
        }
        _ => Err(format!(
            "Invalid {kind}:// URL. Use {kind}://, {kind}://<N>, or {kind}://<owner>/<repo>/<N>."
        )),
    }
}

fn resolve_skill(path: &str) -> Result<String, String> {
    if path.is_empty() {
        let skills = crate::skills::discover_skills();
        if skills.is_empty() {
            return Ok("(no skills discovered)".to_string());
        }
        let mut out = String::from("Discovered skills:\n");
        for s in skills {
            out.push_str(&format!("- skill://{} — {}\n", s.name, s.summary));
        }
        return Ok(out);
    }
    crate::skills::load_skill_content(path)
        .map(|(_, content)| content)
        .ok_or_else(|| format!("Skill `{path}` not found."))
}

fn local_root_dir() -> PathBuf {
    crate::config::spavn_dir().join("local")
}

fn validate_local_rel(name: &str) -> Result<PathBuf, String> {
    let clean = name.trim().trim_start_matches('/');
    if clean.is_empty() {
        return Err("local:// path must name a file (e.g. local://notes.md).".to_string());
    }
    let rel = Path::new(clean);
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(_) => {}
            _ => {
                return Err(format!(
                    "Invalid local:// path `{clean}`: path traversal is not allowed."
                ))
            }
        }
    }
    Ok(local_root_dir().join(rel))
}

fn resolve_local(path: &str) -> Result<String, String> {
    let root = local_root_dir();
    if path.is_empty() {
        if !root.is_dir() {
            return Ok("(local:// store is empty)".to_string());
        }
        let mut names = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&root) {
            for e in entries.flatten() {
                if let Some(n) = e.file_name().to_str() {
                    names.push(n.to_string());
                }
            }
        }
        names.sort();
        if names.is_empty() {
            return Ok("(local:// store is empty)".to_string());
        }
        return Ok(names
            .into_iter()
            .map(|n| format!("- local://{n}"))
            .collect::<Vec<_>>()
            .join("\n"));
    }
    let full = validate_local_rel(path)?;
    std::fs::read_to_string(&full).map_err(|e| format!("local://{path} could not be read: {e}"))
}

fn resolve_session(path: &str, query: &HashMap<String, String>) -> Result<String, String> {
    let dir = crate::config::spavn_dir().join("sessions");
    if path.is_empty() {
        if !dir.is_dir() {
            return Ok("(no sessions recorded)".to_string());
        }
        let mut items: Vec<(std::time::SystemTime, String)> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                    let mtime = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::UNIX_EPOCH);
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        items.push((mtime, stem.to_string()));
                    }
                }
            }
        }
        items.sort_by_key(|a| std::cmp::Reverse(a.0));
        if items.is_empty() {
            return Ok("(no sessions recorded)".to_string());
        }
        return Ok(items
            .into_iter()
            .take(20)
            .map(|(_, id)| format!("- session://{id}"))
            .collect::<Vec<_>>()
            .join("\n"));
    }
    let clean = path.trim_end_matches(".jsonl");
    if clean.contains('/') || clean.contains("..") {
        return Err(format!("Invalid session id `{path}`."));
    }
    let file = dir.join(format!("{clean}.jsonl"));
    let msgs = crate::session::load_session(&file);
    if msgs.is_empty() {
        return Err(format!("Session `{clean}` not found or empty."));
    }
    let max_turns = query
        .get("turns")
        .and_then(|v| v.parse::<isize>().ok())
        .unwrap_or(-10);
    let mut lines = Vec::new();
    for m in &msgs {
        if m.role == "system" {
            continue;
        }
        let preview = m
            .content
            .as_deref()
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(180)
            .collect::<String>();
        let tool_tag = m
            .tool_calls
            .as_ref()
            .map(|tcs| {
                let names: Vec<&str> = tcs.iter().map(|t| t.function.name.as_str()).collect();
                format!(" [tools: {}]", names.join(", "))
            })
            .unwrap_or_default();
        lines.push(format!("{}:{tool_tag} {}", m.role.to_uppercase(), preview));
    }
    let selected: Vec<String> = if max_turns < 0 {
        let take = (-max_turns) as usize;
        let skip = lines.len().saturating_sub(take);
        lines.into_iter().skip(skip).collect()
    } else {
        lines.into_iter().take(max_turns as usize).collect()
    };
    Ok(selected.join("\n"))
}

fn resolve_proc(path: &str) -> Result<String, String> {
    if path.is_empty() {
        return Ok(crate::tools::shell::handle_bg_job_slash("list"));
    }
    Ok(crate::tools::shell::handle_bg_job_slash(path))
}

/// Resolves an internal URL for `read`.
pub fn read_internal_url(
    cwd: &Path,
    raw: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> String {
    let Some((scheme, path, query)) = split_scheme_path_query(raw) else {
        return format!("Invalid internal URL `{raw}`.");
    };
    let res = match scheme {
        "git" => resolve_git(cwd, path, &query),
        "pr" => resolve_gh_entity(cwd, "pr", path),
        "issue" => resolve_gh_entity(cwd, "issue", path),
        "skill" => resolve_skill(path),
        "local" => resolve_local(path),
        "session" | "history" => resolve_session(path, &query),
        "proc" => resolve_proc(path),
        other => Err(format!("Unsupported internal URL scheme `{other}://`.")),
    };
    match res {
        Ok(text) => slice_lines(&text, start_line, end_line),
        Err(e) => format!("[{scheme}:// error] {e}"),
    }
}

/// Handles writes to writable internal URLs (`local://<name>` and `proc://<id>/kill`).
pub fn write_internal_url(raw: &str, content: &str) -> Result<String, String> {
    let Some((scheme, path, _)) = split_scheme_path_query(raw) else {
        return Err(format!("Invalid internal URL `{raw}`."));
    };
    match scheme {
        "local" => {
            let full = validate_local_rel(path)?;
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create local:// dir: {e}"))?;
            }
            std::fs::write(&full, content)
                .map_err(|e| format!("Failed to write local://{path}: {e}"))?;
            Ok(format!(
                "Successfully wrote {} bytes to local://{}",
                content.len(),
                path
            ))
        }
        "proc" => {
            if let Some(id) = path.strip_suffix("/kill") {
                Ok(crate::tools::shell::handle_bg_job_slash(&format!(
                    "kill {}",
                    id.trim()
                )))
            } else {
                Err("proc:// only supports write to `proc://<id>/kill`.".to_string())
            }
        }
        other => Err(format!(
            "`{other}://` is read-only. Writable internal URLs: `local://<name>` and `proc://<id>/kill`."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_internal_url_schemes() {
        assert!(is_internal_url("git://"));
        assert!(is_internal_url("git://diff/staged?stat=1"));
        assert!(is_internal_url("pr://42/diff"));
        assert!(is_internal_url("issue://10"));
        assert!(is_internal_url("skill://critic"));
        assert!(is_internal_url("local://scratch.md"));
        assert!(is_internal_url("session://abc"));
        assert!(is_internal_url("proc://"));
        assert!(!is_internal_url("src/main.rs"));
        assert!(!is_internal_url("https://example.com"));
    }

    #[test]
    fn git_protocol_reads_status_and_log_in_repo() {
        let tmp = tempfile_dir("internal-git");
        let _ = Command::new("git")
            .args(["init"])
            .current_dir(&tmp)
            .output();
        let _ = Command::new("git")
            .args(["config", "core.fsmonitor", "false"])
            .current_dir(&tmp)
            .output();
        let _ = Command::new("git")
            .args(["config", "user.email", "t@t.dev"])
            .current_dir(&tmp)
            .output();
        let _ = Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(&tmp)
            .output();
        std::fs::write(tmp.join("a.txt"), "hello\n").unwrap();
        let _ = Command::new("git")
            .args(["add", "a.txt"])
            .current_dir(&tmp)
            .output();
        let _ = Command::new("git")
            .args(["commit", "-m", "init commit"])
            .current_dir(&tmp)
            .output();

        let overview = read_internal_url(&tmp, "git://", None, None);
        assert!(overview.contains("init commit"), "overview={overview}");

        let log = read_internal_url(&tmp, "git://log?limit=5", None, None);
        assert!(log.contains("init commit"), "log={log}");

        std::fs::write(tmp.join("a.txt"), "hello\nworld\n").unwrap();
        let diff = read_internal_url(&tmp, "git://diff", None, None);
        assert!(diff.contains("+world"), "diff={diff}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn local_protocol_rejects_traversal_and_roundtrips() {
        assert!(write_internal_url("local://../escape.txt", "x").is_err());
        let name = format!("test-unit-{}.md", std::process::id());
        let url = format!("local://{name}");
        let res = write_internal_url(&url, "hello local\nline 2\n").unwrap();
        assert!(res.starts_with("Successfully wrote"));
        let got = read_internal_url(Path::new("."), &url, Some(2), Some(2));
        assert!(got.contains("line 2"), "got={got}");
        let _ = std::fs::remove_file(local_root_dir().join(name));
    }

    fn tempfile_dir(prefix: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "spavn-{}-{}-{}",
            prefix,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}
