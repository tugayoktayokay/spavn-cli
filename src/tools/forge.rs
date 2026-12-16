//! OMP `github` / `gitlab` tool surfaces, implemented as thin wrappers over the same
//! `gh` / `glab` CLIs OMP uses. Keeps spavn dependency-free (no HTTP/auth state of its own) and
//! inherits the user's existing CLI credentials and enterprise-host configuration.

use super::*;

fn cli_str(args: &Value, keys: &[&str]) -> String {
    get_str_alias(args, keys).trim().to_string()
}

fn cli_flag(args: &Value, keys: &[&str]) -> bool {
    keys.iter()
        .any(|k| args.get(*k).and_then(Value::as_bool).unwrap_or(false))
}

fn cli_str_list(args: &Value, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for k in keys {
        if let Some(arr) = args.get(*k).and_then(Value::as_array) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    if !s.trim().is_empty() {
                        out.push(s.trim().to_string());
                    }
                }
            }
        } else if let Some(s) = args.get(*k).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                out.push(s.trim().to_string());
            }
        }
    }
    out
}

fn run_cli(bin: &str, args: &[String], cwd: &Path, timeout_sec: u64) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args).current_dir(cwd);
    cmd.env("NO_COLOR", "1")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GLAB_PROMPT_DISABLED", "1");
    let (code, out, err, timed_out) = run_command_with_timeout(cmd, timeout_sec)?;
    let stdout = String::from_utf8_lossy(&out).trim_end().to_string();
    let stderr = String::from_utf8_lossy(&err).trim_end().to_string();
    if timed_out {
        return Err(format!("`{bin}` timed out after {timeout_sec}s"));
    }
    if code == 0 {
        return Ok(stdout);
    }
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    let lower = detail.to_lowercase();
    if bin == "gh"
        && (lower.contains("gh auth login") || lower.contains("not logged into any github hosts"))
    {
        return Err("GitHub CLI is not authenticated. Run `gh auth login`.".to_string());
    }
    if bin == "glab"
        && (lower.contains("glab auth login")
            || lower.contains("401 unauthorized")
            || lower.contains("not been authenticated"))
    {
        return Err("GitLab CLI is not authenticated. Run `glab auth login`.".to_string());
    }
    let detail: String = detail.chars().take(4000).collect();
    Err(format!(
        "`{bin} {}` failed (exit {code}): {detail}",
        args.join(" ")
    ))
}

fn parse_line_range(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if let Some((base, suffix)) = trimmed.rsplit_once(':') {
        let ok = !base.is_empty()
            && suffix.contains('-')
            && suffix.chars().any(|c| c.is_ascii_digit())
            && suffix.chars().all(|c| c.is_ascii_digit() || c == '-');
        if ok {
            return (base.to_string(), Some(suffix.to_string()));
        }
    }
    (trimmed.to_string(), None)
}

fn apply_line_range(text: &str, range: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if let Some(tail) = range.strip_prefix('-') {
        if let Ok(n) = tail.parse::<usize>() {
            let start = total.saturating_sub(n);
            return format!(
                "{}:1-{} of {}\n{}",
                "",
                total,
                total,
                lines[start..].join("\n")
            );
        }
    }
    let mut parts = range.split('-');
    let start = parts
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let end = parts
        .next()
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(total);
    if start == 0 || end < start {
        return text.to_string();
    }
    let end = end.min(total);
    let start = start.min(total);
    let body = lines
        .get(start.saturating_sub(1)..end)
        .unwrap_or(&[])
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{}:{}", start + i, l))
        .collect::<Vec<_>>()
        .join("\n");
    format!("[{start}-{end} of {total}]\n{body}")
}

fn gh_repo(cwd: &Path, args: &Value) -> Result<String, String> {
    let repo = cli_str(args, &["repo"]);
    if !repo.is_empty() {
        return Ok(repo);
    }
    let out = run_cli(
        "gh",
        &[
            "repo".into(),
            "view".into(),
            "--json".into(),
            "nameWithOwner".into(),
            "--jq".into(),
            ".nameWithOwner".into(),
        ],
        cwd,
        30,
    )?;
    if out.trim().is_empty() {
        return Err(
            "Unable to resolve GitHub repository; pass `repo` or run inside a repo.".to_string(),
        );
    }
    Ok(out.trim().to_string())
}

fn with_repo(args: &[String], repo: &str) -> Vec<String> {
    if repo.is_empty() {
        args.to_vec()
    } else {
        let mut out = args.to_vec();
        out.push("--repo".to_string());
        out.push(repo.to_string());
        out
    }
}

fn push_opt(args: &mut Vec<String>, flag: &str, value: &str) {
    if !value.trim().is_empty() {
        args.push(flag.to_string());
        args.push(value.trim().to_string());
    }
}

pub(crate) fn exec_github(ctx: &mut ToolContext, args: &Value) -> String {
    let op = get_str_alias(args, &["op", "operation"])
        .trim()
        .to_lowercase();
    if op.is_empty() {
        return "github error: missing required `op`.".to_string();
    }
    let cwd = ctx.effective_workspace_cwd();
    let write_op = matches!(
        op.as_str(),
        "pr_create" | "pr_update" | "pr_checkout" | "pr_push"
    );
    if write_op && ctx.phase == crate::spavn_engine::AgentPhase::Plan {
        return format!(
            "[SPAVN] READ-ONLY PHASE (PLAN): github op `{op}` is locked. Present your plan and stop."
        );
    }
    let repo = cli_str(args, &["repo"]);
    let result: Result<String, String> = match op.as_str() {
        "repo_view" => {
            let mut a = vec!["repo".into(), "view".into()];
            if !repo.is_empty() {
                a.push(repo.clone());
            }
            a.extend([
                "--json".into(),
                "nameWithOwner,description,url,sshUrl,defaultBranchRef,primaryLanguage,stargazerCount,forkCount,isArchived,isFork,visibility,updatedAt".into(),
            ]);
            run_cli("gh", &a, &cwd, 45)
        }
        "file_read" => {
            let raw_path = cli_str(args, &["path"]);
            let (path, range) = parse_line_range(&raw_path);
            if path.is_empty() {
                return "github error: `file_read` requires `path`.".to_string();
            }
            let repo = match gh_repo(&cwd, args) {
                Ok(r) => r,
                Err(e) => return format!("github error: {e}"),
            };
            let mut endpoint = format!("repos/{}/contents/{}", repo, path.trim_start_matches('/'));
            let branch = cli_str(args, &["branch", "ref"]);
            if !branch.is_empty() {
                endpoint.push_str(&format!("?ref={}", branch));
            }
            let a = vec![
                "api".into(),
                endpoint,
                "-H".into(),
                "Accept: application/vnd.github.raw+json".into(),
            ];
            run_cli("gh", &a, &cwd, 45).map(|text| match range {
                Some(r) => apply_line_range(&text, &r),
                None => text,
            })
        }
        "pr_create" => {
            let mut a = vec!["pr".into(), "create".into()];
            a = with_repo(&a, &repo);
            push_opt(&mut a, "--title", &cli_str(args, &["title"]));
            push_opt(&mut a, "--body", &cli_str(args, &["body"]));
            push_opt(&mut a, "--base", &cli_str(args, &["base"]));
            push_opt(&mut a, "--head", &cli_str(args, &["head"]));
            for label in cli_str_list(args, &["label", "labels"]) {
                push_opt(&mut a, "--label", &label);
            }
            for r in cli_str_list(args, &["reviewer", "reviewers"]) {
                push_opt(&mut a, "--reviewer", &r);
            }
            for r in cli_str_list(args, &["assignee", "assignees"]) {
                push_opt(&mut a, "--assignee", &r);
            }
            if cli_flag(args, &["draft"]) {
                a.push("--draft".into());
            }
            if cli_flag(args, &["fill"]) {
                a.push("--fill".into());
            }
            run_cli("gh", &a, &cwd, 60)
        }
        "pr_update" => (|| -> Result<String, String> {
            let pr = cli_str(args, &["pr", "number"]);
            if pr.is_empty() {
                return Err("github error: `pr_update` requires `pr`.".to_string());
            }
            let mut a = vec!["pr".into(), "edit".into(), pr.clone()];
            a = with_repo(&a, &repo);
            push_opt(&mut a, "--title", &cli_str(args, &["title"]));
            push_opt(&mut a, "--body", &cli_str(args, &["body"]));
            push_opt(&mut a, "--base", &cli_str(args, &["base"]));
            for label in cli_str_list(args, &["label", "labels"]) {
                push_opt(&mut a, "--add-label", &label);
            }
            for r in cli_str_list(args, &["reviewer", "reviewers"]) {
                push_opt(&mut a, "--add-reviewer", &r);
            }
            for r in cli_str_list(args, &["assignee", "assignees"]) {
                push_opt(&mut a, "--add-assignee", &r);
            }
            let mut out = run_cli("gh", &a, &cwd, 60)?;
            let state = cli_str(args, &["state"]);
            if state == "closed" || state == "open" {
                let mut s = vec![
                    "pr".into(),
                    if state == "closed" {
                        "close".into()
                    } else {
                        "reopen".into()
                    },
                    pr,
                ];
                s = with_repo(&s, &repo);
                out.push_str(&run_cli("gh", &s, &cwd, 60)?);
            }
            Ok(out.trim().to_string())
        })(),
        "pr_checkout" => {
            let pr = cli_str(args, &["pr", "number"]);
            if pr.is_empty() {
                return "github error: `pr_checkout` requires `pr`.".to_string();
            }
            let mut a = vec!["pr".into(), "checkout".into(), pr];
            a = with_repo(&a, &repo);
            if cli_flag(args, &["force", "forceWithLease"]) {
                a.push("--force".into());
            }
            run_cli("gh", &a, &cwd, 120)
        }
        "pr_push" => {
            let mut a = vec!["push".into()];
            if cli_flag(args, &["forceWithLease", "force_with_lease"]) {
                a.push("--force-with-lease".into());
            }
            run_cli("git", &a, &cwd, 180)
        }
        "search_issues" | "search_prs" | "search_code" | "search_commits" | "search_repos" => {
            let kind = match op.as_str() {
                "search_issues" => "issues",
                "search_prs" => "prs",
                "search_code" => "code",
                "search_commits" => "commits",
                _ => "repos",
            };
            let query = cli_str(args, &["query", "q"]);
            let mut a = vec!["search".into(), kind.into(), query];
            if !repo.is_empty() && matches!(kind, "issues" | "prs" | "code" | "commits") {
                push_opt(&mut a, "--repo", &repo);
            }
            if let Some(limit) = args.get("limit").and_then(Value::as_u64) {
                push_opt(&mut a, "--limit", &limit.to_string());
            }
            let state = cli_str(args, &["state"]);
            if !state.is_empty() {
                push_opt(&mut a, "--state", &state);
            }
            push_opt(&mut a, "--created", &cli_str(args, &["since"]));
            run_cli("gh", &a, &cwd, 60)
        }
        "run_watch" => {
            let run = cli_str(args, &["run"]);
            if run.is_empty() {
                return "github error: `run_watch` requires `run` (id or URL).".to_string();
            }
            let mut a = vec!["run".into(), "watch".into(), run];
            a = with_repo(&a, &repo);
            a.push("--exit-status".into());
            run_cli("gh", &a, &cwd, 1800)
        }
        other => Err(format!("github error: unsupported op `{other}`.")),
    };
    format_github_result(result, &cwd)
}

fn format_github_result(result: Result<String, String>, _cwd: &Path) -> String {
    match result {
        Ok(out) if out.trim().is_empty() => "(no output)".to_string(),
        Ok(out) => out,
        Err(e) => e,
    }
}

fn gitlab_project(cwd: &Path, args: &Value) -> Result<String, String> {
    let repo = cli_str(args, &["repo", "project"]);
    if !repo.is_empty() {
        return Ok(repo);
    }
    if let Ok(out) = run_cli(
        "glab",
        &["repo".into(), "view".into(), "-F".into(), "json".into()],
        cwd,
        30,
    ) {
        if let Ok(v) = serde_json::from_str::<Value>(&out) {
            if let Some(p) = v.get("path_with_namespace").and_then(Value::as_str) {
                if !p.trim().is_empty() {
                    return Ok(p.to_string());
                }
            }
        }
    }
    let out = run_cli(
        "git",
        &["remote".into(), "get-url".into(), "origin".into()],
        cwd,
        15,
    )?;
    let url = out.trim().trim_end_matches(".git");
    let path = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let path = path.split_once('@').map(|(_, rest)| rest).unwrap_or(path);
    let mut parts = path.split('/');
    let _host = parts.next();
    let rest: Vec<&str> = parts.filter(|p| !p.is_empty()).collect();
    if rest.is_empty() {
        return Err("Unable to resolve GitLab project; pass `repo` (group/project).".to_string());
    }
    Ok(rest.join("/"))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn glab_api(cwd: &Path, endpoint: &str, repo: &str) -> Result<String, String> {
    let mut a = vec!["api".into(), endpoint.to_string()];
    if !repo.is_empty() {
        a.push("-R".into());
        a.push(repo.to_string());
    }
    run_cli("glab", &a, cwd, 60)
}

pub(crate) fn exec_gitlab(ctx: &mut ToolContext, args: &Value) -> String {
    let op = get_str_alias(args, &["op", "operation"])
        .trim()
        .to_lowercase();
    if op.is_empty() {
        return "gitlab error: missing required `op`.".to_string();
    }
    let write_op = matches!(
        op.as_str(),
        "mr_create"
            | "mr_update"
            | "mr_checkout"
            | "mr_push"
            | "mr_note"
            | "mr_discussion_resolve"
            | "job_retry"
            | "ci_lint"
    );
    if write_op && ctx.phase == crate::spavn_engine::AgentPhase::Plan {
        return format!(
            "[SPAVN] READ-ONLY PHASE (PLAN): gitlab op `{op}` is locked. Present your plan and stop."
        );
    }
    let cwd = ctx.effective_workspace_cwd();
    let repo = cli_str(args, &["repo", "project"]);
    let result: Result<String, String> = match op.as_str() {
        "repo_view" => {
            let mut a = vec!["repo".into(), "view".into()];
            if !repo.is_empty() {
                a.push(repo.clone());
            }
            run_cli("glab", &a, &cwd, 45)
        }
        "file_read" => {
            let raw_path = cli_str(args, &["path"]);
            let (path, range) = parse_line_range(&raw_path);
            if path.is_empty() {
                return "gitlab error: `file_read` requires `path`.".to_string();
            }
            let project = match gitlab_project(&cwd, args) {
                Ok(p) => p,
                Err(e) => return format!("gitlab error: {e}"),
            };
            let ref_name = {
                let r = cli_str(args, &["ref", "branch"]);
                if r.is_empty() {
                    "HEAD".to_string()
                } else {
                    r
                }
            };
            let endpoint = format!(
                "projects/{}/repository/files/{}/raw?ref={}",
                percent_encode(&project),
                percent_encode(path.trim_start_matches('/')),
                percent_encode(&ref_name)
            );
            glab_api(&cwd, &endpoint, &repo).map(|text| match range {
                Some(r) => apply_line_range(&text, &r),
                None => text,
            })
        }
        "issue_view" => {
            let issue = cli_str(args, &["issue", "iid"]);
            if issue.is_empty() {
                return "gitlab error: `issue_view` requires `issue`.".to_string();
            }
            let mut a = vec!["issue".into(), "view".into(), issue];
            if !repo.is_empty() {
                a.push("-R".into());
                a.push(repo.clone());
            }
            run_cli("glab", &a, &cwd, 45)
        }
        "mr_create" => {
            let mut a = vec!["mr".into(), "create".into(), "--yes".into()];
            if !repo.is_empty() {
                a.push("-R".into());
                a.push(repo.clone());
            }
            push_opt(&mut a, "--title", &cli_str(args, &["title"]));
            push_opt(
                &mut a,
                "--description",
                &cli_str(args, &["body", "description"]),
            );
            push_opt(
                &mut a,
                "--source-branch",
                &cli_str(args, &["sourceBranch", "source_branch"]),
            );
            push_opt(
                &mut a,
                "--target-branch",
                &cli_str(args, &["targetBranch", "target_branch"]),
            );
            if cli_flag(args, &["draft"]) {
                a.push("--draft".into());
            }
            if cli_flag(args, &["fill"]) {
                a.push("--fill".into());
            }
            run_cli("glab", &a, &cwd, 60)
        }
        "mr_update" => {
            let mr = cli_str(args, &["mr", "iid"]);
            if mr.is_empty() {
                return "gitlab error: `mr_update` requires `mr`.".to_string();
            }
            let mut a = vec!["mr".into(), "update".into(), mr];
            if !repo.is_empty() {
                a.push("-R".into());
                a.push(repo.clone());
            }
            push_opt(&mut a, "--title", &cli_str(args, &["title"]));
            push_opt(
                &mut a,
                "--description",
                &cli_str(args, &["body", "description"]),
            );
            push_opt(
                &mut a,
                "--target-branch",
                &cli_str(args, &["targetBranch", "target_branch"]),
            );
            if cli_flag(args, &["draft"]) {
                a.push("--draft".into());
            }
            run_cli("glab", &a, &cwd, 60)
        }
        "mr_checkout" => {
            let mr = cli_str(args, &["mr", "iid"]);
            if mr.is_empty() {
                return "gitlab error: `mr_checkout` requires `mr`.".to_string();
            }
            let mut a = vec!["mr".into(), "checkout".into(), mr];
            if !repo.is_empty() {
                a.push("-R".into());
                a.push(repo.clone());
            }
            if cli_flag(args, &["force"]) {
                a.push("--force".into());
            }
            run_cli("glab", &a, &cwd, 120)
        }
        "mr_push" => {
            let mut a = vec!["push".into()];
            if cli_flag(args, &["forceWithLease", "force_with_lease"]) {
                a.push("--force-with-lease".into());
            }
            run_cli("git", &a, &cwd, 180)
        }
        "mr_discussions" => {
            let mr = cli_str(args, &["mr", "iid"]);
            if mr.is_empty() {
                return "gitlab error: `mr_discussions` requires `mr`.".to_string();
            }
            let project = match gitlab_project(&cwd, args) {
                Ok(p) => p,
                Err(e) => return format!("gitlab error: {e}"),
            };
            glab_api(
                &cwd,
                &format!(
                    "projects/{}/merge_requests/{}/discussions",
                    percent_encode(&project),
                    mr
                ),
                &repo,
            )
        }
        "mr_note" => {
            let mr = cli_str(args, &["mr", "iid"]);
            let body = cli_str(args, &["body", "note"]);
            if mr.is_empty() || body.is_empty() {
                return "gitlab error: `mr_note` requires `mr` and `body`.".to_string();
            }
            let mut a = vec!["mr".into(), "note".into(), mr, "-m".into(), body];
            if !repo.is_empty() {
                a.push("-R".into());
                a.push(repo.clone());
            }
            run_cli("glab", &a, &cwd, 60)
        }
        "search_mrs" | "search_issues" | "search_code" | "search_commits" | "search_projects" => {
            let scope = match op.as_str() {
                "search_mrs" => "merge_requests",
                "search_issues" => "issues",
                "search_code" => "blobs",
                "search_commits" => "commits",
                _ => "projects",
            };
            let query = cli_str(args, &["query", "q"]);
            let endpoint = format!("search?scope={}&search={}", scope, percent_encode(&query));
            glab_api(&cwd, &endpoint, &repo)
        }
        "pipeline_list" => {
            let mut a = vec!["ci".into(), "list".into()];
            if !repo.is_empty() {
                a.push("-R".into());
                a.push(repo.clone());
            }
            run_cli("glab", &a, &cwd, 60)
        }
        "pipeline_view" => {
            let pid = cli_str(args, &["pipeline"]);
            if pid.is_empty() {
                return "gitlab error: `pipeline_view` requires `pipeline`.".to_string();
            }
            let mut a = vec!["ci".into(), "view".into(), pid];
            if !repo.is_empty() {
                a.push("-R".into());
                a.push(repo.clone());
            }
            run_cli("glab", &a, &cwd, 60)
        }
        "job_log" => {
            let job = cli_str(args, &["job"]);
            if job.is_empty() {
                return "gitlab error: `job_log` requires `job`.".to_string();
            }
            let mut a = vec!["ci".into(), "trace".into(), job];
            if !repo.is_empty() {
                a.push("-R".into());
                a.push(repo.clone());
            }
            run_cli("glab", &a, &cwd, 60)
        }
        other => Err(format!("gitlab error: unsupported op `{other}`.")),
    };
    match result {
        Ok(out) if out.trim().is_empty() => "(no output)".to_string(),
        Ok(out) => out,
        Err(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::with_var;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spavn-forge-{}-{}-{}",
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
    fn github_missing_op_and_plan_write_lock() {
        let dir = temp_dir("plan");
        let mut ctx = ToolContext::new(
            AccessMode::Auto,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Plan,
        );
        ctx.can_prompt = false;
        let missing = exec_github(&mut ctx, &json!({}));
        assert!(missing.contains("missing required `op`"), "{missing}");
        let locked = exec_github(&mut ctx, &json!({"op": "pr_create", "title": "x"}));
        assert!(locked.contains("READ-ONLY PHASE (PLAN)"), "{locked}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn github_repo_view_calls_gh_with_expected_arguments() {
        let dir = temp_dir("gh");
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let script = bin.join("gh");
        fs::write(
            &script,
            "#!/bin/sh\nif [ \"$1\" = repo ] && [ \"$2\" = view ]; then echo '{\"nameWithOwner\":\"o/r\"}'; exit 0; fi\necho unexpected >&2; exit 2\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut ctx = ToolContext::new(
            AccessMode::Auto,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        ctx.can_prompt = false;
        let prev_path = std::env::var("PATH").unwrap_or_default();
        let new_path = format!("{}:{}", bin.display(), prev_path);
        let out = with_var("PATH", &new_path, || {
            exec_github(&mut ctx, &json!({"op": "repo_view", "repo": "o/r"}))
        });
        assert!(out.contains("nameWithOwner"), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn line_range_parser_keeps_colon_names_and_slices() {
        let (path, range) = parse_line_range("src/a.rs:10-12");
        assert_eq!(path, "src/a.rs");
        assert_eq!(range.as_deref(), Some("10-12"));
        let (path, range) = parse_line_range("notes:80");
        assert_eq!(path, "notes:80");
        assert!(range.is_none());
        let sliced = apply_line_range("a\nb\nc\nd\ne\n", "2-3");
        assert!(sliced.contains("2:b"), "{sliced}");
        assert!(sliced.contains("3:c"), "{sliced}");
        assert!(!sliced.contains("4:d"), "{sliced}");
    }
}
