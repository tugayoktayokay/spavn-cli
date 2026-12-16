//! Offline security scanner for the OMP `security_scan` tool surface.
//!
//! OMP delegates scans to its native coordinator; spavn runs a deterministic local pass over
//! the workspace (secret/credential patterns), writes a JSON report under
//! `~/.spavn/security/<project>/latest.json`, and supports status/validate operations on it.
//! Actions that need external providers return a clear unconfigured error instead of pretending.

use super::*;
use regex::Regex;
use std::sync::OnceLock;

const MAX_FILE_BYTES: u64 = 512 * 1024;
const MAX_FILES: usize = 5_000;

fn patterns() -> &'static [(&'static str, &'static str, Regex)] {
    static PATTERNS: OnceLock<Vec<(&'static str, &'static str, Regex)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            (
                "aws-access-key",
                "high",
                Regex::new(r"AKIA[0-9A-Z]{16}").unwrap(),
            ),
            (
                "private-key",
                "high",
                Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----").unwrap(),
            ),
            (
                "github-token",
                "high",
                Regex::new(r"gh[pousr]_[A-Za-z0-9]{20,}").unwrap(),
            ),
            (
                "slack-token",
                "high",
                Regex::new(r"xox[baprs]-[A-Za-z0-9-]{10,}").unwrap(),
            ),
            (
                "openai-key",
                "high",
                Regex::new(r"sk-(?:proj-)?[A-Za-z0-9]{20,}").unwrap(),
            ),
            (
                "hardcoded-credential",
                "medium",
                Regex::new(
                    r#"(?i)(api[_-]?key|secret[_-]?key|password|passwd|access[_-]?token)\s*[:=]\s*["'][^"'\s]{8,}["']"#,
                )
                .unwrap(),
            ),
        ]
    })
}

fn report_path(cwd: &str) -> PathBuf {
    crate::config::spavn_dir()
        .join("security")
        .join(crate::spavn_engine::project_slug(cwd))
        .join("latest.json")
}

fn skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | ".spavn"
            | "node_modules"
            | "target"
            | "vendor"
            | "dist"
            | "build"
            | "DerivedData"
            | ".next"
            | ".cache"
    )
}

fn walk_files(root: &Path, out: &mut Vec<PathBuf>) {
    if out.len() >= MAX_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_FILES {
            break;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if !skip_dir(&name) && !name.starts_with('.') {
                walk_files(&path, out);
            }
        } else if ft.is_file()
            && entry
                .metadata()
                .map(|m| m.len() <= MAX_FILE_BYTES)
                .unwrap_or(false)
        {
            out.push(path);
        }
    }
}

fn within_any(path: &Path, roots: &[PathBuf]) -> bool {
    if roots.is_empty() {
        return false;
    }
    roots.iter().any(|r| path.starts_with(r))
}

fn parse_path_list(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn redact_line(line: &str, re: &Regex) -> String {
    let mut text = line.trim().to_string();
    // Simple, safe redaction: replace every match with [REDACTED].
    text = re.replace_all(&text, "[REDACTED]").to_string();
    if text.chars().count() > 160 {
        text = text.chars().take(160).collect::<String>() + "…";
    }
    text
}

fn scan_files(_root: &Path, files: &[PathBuf], cwd: &Path) -> Vec<Value> {
    let mut findings = Vec::new();
    let mut id = 0usize;
    for file in files {
        let Ok(bytes) = fs::read(file) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (lineno, line) in text.lines().enumerate() {
            for (kind, severity, re) in patterns() {
                if re.is_match(line) {
                    id += 1;
                    let rel = file
                        .strip_prefix(cwd)
                        .unwrap_or(file)
                        .to_string_lossy()
                        .replace('\\', "/");
                    findings.push(json!({
                        "id": format!("f-{id}"),
                        "kind": kind,
                        "severity": severity,
                        "path": rel,
                        "line": lineno + 1,
                        "preview": redact_line(line, re),
                        "validation_status": "unvalidated",
                    }));
                }
            }
        }
    }
    findings
}

fn print_report(report: &Value) -> String {
    let scan_id = report.get("scan_id").and_then(Value::as_str).unwrap_or("?");
    let findings = report
        .get("findings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = format!(
        "Security scan {} — {} finding(s)\n",
        scan_id,
        findings.len()
    );
    for f in findings.iter().take(100) {
        out.push_str(&format!(
            "- {} [{}] {} {}:{} — {}\n",
            f.get("id").and_then(Value::as_str).unwrap_or("?"),
            f.get("severity").and_then(Value::as_str).unwrap_or("?"),
            f.get("kind").and_then(Value::as_str).unwrap_or("?"),
            f.get("path").and_then(Value::as_str).unwrap_or("?"),
            f.get("line").and_then(Value::as_u64).unwrap_or(0),
            f.get("preview").and_then(Value::as_str).unwrap_or("")
        ));
    }
    if findings.len() > 100 {
        out.push_str(&format!("... {} more findings\n", findings.len() - 100));
    }
    out.trim_end().to_string()
}

pub(crate) fn exec_security_scan(ctx: &mut ToolContext, args: &Value) -> String {
    let action = get_str_alias(args, &["action"]).trim().to_lowercase();
    let action = if action.is_empty() {
        "start"
    } else {
        action.as_str()
    };
    let cwd = ctx.effective_workspace_cwd();
    let cwd_str = cwd.to_string_lossy().to_string();
    let report = report_path(&cwd_str);
    match action {
        "preflight" => {
            let target = get_str_alias(args, &["target_kind"]);
            let target = if target.is_empty() { "repository" } else { target };
            let include = parse_path_list(args, "include_paths");
            let exclude = parse_path_list(args, "exclude_paths");
            format!(
                "Security preflight ready for {} (target_kind={}, include={}, exclude={}). \
                 Run action=start to scan; local patterns cover secrets and hardcoded credentials.",
                cwd.display(),
                target,
                include.len(),
                exclude.len()
            )
        }
        "start" => {
            let includes = parse_path_list(args, "include_paths");
            let excludes = parse_path_list(args, "exclude_paths");
            let include_roots: Vec<PathBuf> = includes
                .iter()
                .map(|p| {
                    let path = Path::new(p);
                    if path.is_absolute() {
                        path.to_path_buf()
                    } else {
                        cwd.join(path)
                    }
                })
                .filter(|p| p.exists())
                .collect();
            let exclude_roots: Vec<PathBuf> = excludes
                .iter()
                .map(|p| {
                    let path = Path::new(p);
                    if path.is_absolute() {
                        path.to_path_buf()
                    } else {
                        cwd.join(path)
                    }
                })
                .collect();
            let mut files = Vec::new();
            let roots: Vec<PathBuf> = if include_roots.is_empty() {
                vec![cwd.clone()]
            } else {
                include_roots
            };
            for root in &roots {
                if root.is_file() {
                    files.push(root.clone());
                } else {
                    walk_files(root, &mut files);
                }
            }
            files.retain(|f| !within_any(f, &exclude_roots));
            files.sort();
            files.dedup();
            let findings = scan_files(&cwd, &files, &cwd);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let scan_id = format!("scan-{stamp}");
            let report_json = json!({
                "scan_id": scan_id,
                "generated_at": stamp,
                "root": cwd.display().to_string(),
                "files_scanned": files.len(),
                "finding_count": findings.len(),
                "findings": findings,
            });
            if let Some(parent) = report.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    return format!("security_scan error: cannot create report dir: {e}");
                }
            }
            if let Err(e) = fs::write(
                &report,
                serde_json::to_string_pretty(&report_json).unwrap_or_default(),
            ) {
                return format!("security_scan error: cannot write report: {e}");
            }
            format!(
                "{}\nReport: {}",
                print_report(&report_json),
                report.display()
            )
        }
        "status" => {
            let Ok(raw) = fs::read_to_string(&report) else {
                return "No security scan report found. Run security_scan with action=start."
                    .to_string();
            };
            match serde_json::from_str::<Value>(&raw) {
                Ok(value) => format!("{}\nReport: {}", print_report(&value), report.display()),
                Err(e) => format!("security_scan error: invalid report: {e}"),
            }
        }
        "cancel" => "No security scan is currently running.".to_string(),
        "validate" => {
            let finding_id = get_str_alias(args, &["finding_id"]).trim();
            let status = get_str_alias(args, &["validation_status"]).trim();
            if finding_id.is_empty() || status.is_empty() {
                return "security_scan error: validate requires `finding_id` and `validation_status`."
                    .to_string();
            }
            let Ok(raw) = fs::read_to_string(&report) else {
                return "security_scan error: no report found; run action=start first.".to_string();
            };
            let mut value: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(e) => return format!("security_scan error: invalid report: {e}"),
            };
            let mut found = false;
            if let Some(list) = value.get_mut("findings").and_then(Value::as_array_mut) {
                for f in list {
                    if f.get("id").and_then(Value::as_str) == Some(finding_id) {
                        f["validation_status"] = json!(status);
                        if let Some(summary) = args.get("validation_summary") {
                            f["validation_summary"] = summary.clone();
                        }
                        found = true;
                    }
                }
            }
            if !found {
                return format!("security_scan error: finding `{finding_id}` not found.");
            }
            if let Err(e) = fs::write(
                &report,
                serde_json::to_string_pretty(&value).unwrap_or_default(),
            ) {
                return format!("security_scan error: cannot write report: {e}");
            }
            format!("Finding {finding_id} marked {status}.")
        }
        other if other.starts_with("cloud") => format!(
            "security_scan error: Codex Security cloud actions are not configured for this build ({other}). Use action=start for the local scanner."
        ),
        other => format!(
            "security_scan error: unknown action `{other}` (expected preflight, start, status, cancel, validate)."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::with_spavn_home;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spavn-security-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn local_scan_finds_and_redacts_hardcoded_secret() {
        let dir = temp_dir("secret");
        fs::write(
            dir.join("config.env"),
            "AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE\npassword = \"supersecret123\"\n",
        )
        .unwrap();
        let home = dir.join("home");
        let mut ctx = ToolContext::new(
            AccessMode::Auto,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        ctx.can_prompt = false;
        let out = with_spavn_home(&home, || {
            let started = exec_security_scan(&mut ctx, &json!({"action": "start"}));
            let status = exec_security_scan(&mut ctx, &json!({"action": "status"}));
            assert!(started.contains("finding"), "{started}");
            assert!(status.contains("f-1"), "{status}");
            assert!(started.contains("[REDACTED]"), "{started}");
            assert!(
                !started.contains("IOSFODNN7EXAMPLE"),
                "secret leaked: {started}"
            );
            let report = home
                .join("security")
                .join(crate::spavn_engine::project_slug(&dir.to_string_lossy()))
                .join("latest.json");
            let value: Value = serde_json::from_str(&fs::read_to_string(report).unwrap()).unwrap();
            assert!(value["finding_count"].as_u64().unwrap() >= 2, "{value}");
            started
        });
        assert!(out.contains("aws-access-key"), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_workspace_reports_zero_findings() {
        let dir = temp_dir("clean");
        fs::write(dir.join("main.rs"), "fn main() { println!(\"ok\"); }\n").unwrap();
        let home = dir.join("home");
        let mut ctx = ToolContext::new(
            AccessMode::Auto,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        ctx.can_prompt = false;
        let out = with_spavn_home(&home, || {
            exec_security_scan(&mut ctx, &json!({"action": "start"}))
        });
        assert!(out.contains("0 finding"), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }
}
