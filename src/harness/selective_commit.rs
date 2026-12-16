//! Selective git commit in a shared worktree using an isolated temporary `GIT_INDEX_FILE`.
//!
//! Ported from OMP's `commit/selective/` design:
//! - Commits ONLY the paths touched by the agent (from `undo_stack` or an explicit subset)
//!   without disturbing any staged or unstaged edits made by the user or sibling agents.
//! - Uses `git read-tree HEAD` → `git add` into a temp index → `git write-tree` →
//!   `git commit-tree` → atomic `git update-ref HEAD <new> <old>` → `git reset -q HEAD -- <paths>`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct SelectiveDraft {
    pub repo_root: PathBuf,
    pub selected_paths: Vec<String>,
    pub untouched_dirty_paths: Vec<String>,
    pub diff_stat: String,
}

#[derive(Debug, Clone)]
pub struct SelectiveCommitResult {
    pub commit_sha: String,
    pub subject: String,
    pub committed_paths: Vec<String>,
    pub untouched_dirty_paths: Vec<String>,
}

struct TempIndexGuard(PathBuf);

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn git_cmd(repo: &Path, index_file: Option<&Path>, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(repo);
    if let Some(idx) = index_file {
        cmd.env("GIT_INDEX_FILE", idx);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("Failed to invoke git: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        Err(format!("git {} failed: {}", args.join(" "), detail))
    }
}

fn repo_root_for(cwd: &Path) -> Result<PathBuf, String> {
    let out = git_cmd(cwd, None, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(out.trim()))
}

fn head_sha(repo: &Path) -> Option<String> {
    git_cmd(repo, None, &["rev-parse", "--verify", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn normalize_repo_rel(repo_root: &Path, cwd: &Path, raw: &str) -> Option<String> {
    let p = Path::new(raw.trim());
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    let canon_repo = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let rel = if let Ok(c) = std::fs::canonicalize(&abs) {
        c.strip_prefix(&canon_repo).ok().map(Path::to_path_buf)
    } else {
        abs.strip_prefix(repo_root)
            .or_else(|_| abs.strip_prefix(&canon_repo))
            .ok()
            .map(Path::to_path_buf)
    }?;
    let s = rel.to_string_lossy().replace('\\', "/");
    if s.is_empty() || s.starts_with("..") {
        None
    } else {
        Some(s)
    }
}

fn dirty_paths_in_repo(repo: &Path) -> Vec<String> {
    let Ok(out) = git_cmd(repo, None, &["status", "--porcelain"]) else {
        return Vec::new();
    };
    let mut paths = BTreeSet::new();
    for line in out.lines() {
        if line.len() < 4 {
            continue;
        }
        let rest = line[3..].trim();
        let target = rest.split(" -> ").last().unwrap_or(rest).trim_matches('"');
        if !target.is_empty() {
            paths.insert(target.to_string());
        }
    }
    paths.into_iter().collect()
}

fn make_temp_index_path(repo: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "spavn-sel-idx-{}-{}-{}.idx",
        std::process::id(),
        nanos,
        repo.file_name().and_then(|n| n.to_str()).unwrap_or("repo")
    ))
}

fn stage_selected_into_temp_index(
    repo: &Path,
    temp_idx: &Path,
    head: Option<&str>,
    selected: &[String],
) -> Result<(), String> {
    // Ensure fresh index file does not exist before read-tree.
    let _ = std::fs::remove_file(temp_idx);
    if let Some(h) = head {
        git_cmd(repo, Some(temp_idx), &["read-tree", h])?;
    }
    let mut to_add: Vec<&str> = Vec::new();
    let mut to_rm: Vec<&str> = Vec::new();
    for rel in selected {
        if repo.join(rel).exists() {
            to_add.push(rel.as_str());
        } else {
            to_rm.push(rel.as_str());
        }
    }
    if !to_add.is_empty() {
        let mut args = vec!["add", "--"];
        args.extend(to_add);
        git_cmd(repo, Some(temp_idx), &args)?;
    }
    if !to_rm.is_empty() {
        let mut args = vec!["rm", "--cached", "--ignore-unmatch", "--"];
        args.extend(to_rm);
        git_cmd(repo, Some(temp_idx), &args)?;
    }
    Ok(())
}

/// Resolves which repository-relative paths should be committed.
pub fn resolve_selected_paths(
    cwd: &Path,
    agent_touched: &[String],
    explicit_paths: Option<&[String]>,
) -> Result<(PathBuf, Vec<String>, Vec<String>), String> {
    let repo_root = repo_root_for(cwd)?;
    let dirty = dirty_paths_in_repo(&repo_root);
    let mut chosen = BTreeSet::new();

    if let Some(explicit) = explicit_paths {
        for raw in explicit {
            if let Some(rel) = normalize_repo_rel(&repo_root, cwd, raw) {
                chosen.insert(rel);
            }
        }
    } else {
        for raw in agent_touched {
            if let Some(rel) = normalize_repo_rel(&repo_root, cwd, raw) {
                chosen.insert(rel);
            }
        }
    }

    if chosen.is_empty() {
        return Err(
            "No agent-touched files found to commit. Edit files first or pass explicit `paths`."
                .to_string(),
        );
    }

    let selected: Vec<String> = chosen.into_iter().collect();
    let untouched: Vec<String> = dirty
        .into_iter()
        .filter(|p| !selected.contains(p))
        .collect();
    Ok((repo_root, selected, untouched))
}

/// Builds a dry-run selective commit draft without touching the repository's real index.
pub fn draft_selective_commit(
    cwd: &Path,
    agent_touched: &[String],
    explicit_paths: Option<&[String]>,
) -> Result<SelectiveDraft, String> {
    let (repo_root, selected, untouched) =
        resolve_selected_paths(cwd, agent_touched, explicit_paths)?;
    let head = head_sha(&repo_root);
    let temp_idx = TempIndexGuard(make_temp_index_path(&repo_root));
    stage_selected_into_temp_index(&repo_root, &temp_idx.0, head.as_deref(), &selected)?;
    let diff_stat = git_cmd(
        &repo_root,
        Some(&temp_idx.0),
        &["diff", "--cached", "--stat"],
    )
    .unwrap_or_default();
    Ok(SelectiveDraft {
        repo_root,
        selected_paths: selected,
        untouched_dirty_paths: untouched,
        diff_stat,
    })
}

/// Commits ONLY `selected_paths` using an isolated temporary index, preserving all other
/// staged and unstaged changes in the shared worktree.
pub fn execute_selective_commit(
    cwd: &Path,
    agent_touched: &[String],
    explicit_paths: Option<&[String]>,
    subject: &str,
    body: Option<&str>,
) -> Result<SelectiveCommitResult, String> {
    let subject = subject.trim();
    if subject.is_empty() {
        return Err("Selective commit requires a non-empty `subject`.".to_string());
    }
    let (repo_root, selected, untouched) =
        resolve_selected_paths(cwd, agent_touched, explicit_paths)?;
    let head = head_sha(&repo_root);
    let temp_idx = TempIndexGuard(make_temp_index_path(&repo_root));
    stage_selected_into_temp_index(&repo_root, &temp_idx.0, head.as_deref(), &selected)?;

    // Ensure the isolated tree actually introduces changes.
    let diff_stat = git_cmd(
        &repo_root,
        Some(&temp_idx.0),
        &["diff", "--cached", "--stat"],
    )?;
    if diff_stat.trim().is_empty() {
        return Err("Selected paths have no changes relative to HEAD.".to_string());
    }

    let tree_sha = git_cmd(&repo_root, Some(&temp_idx.0), &["write-tree"])?
        .trim()
        .to_string();

    let mut commit_args: Vec<&str> = vec!["commit-tree", &tree_sha];
    if let Some(ref h) = head {
        commit_args.push("-p");
        commit_args.push(h.as_str());
    }
    commit_args.push("-m");
    commit_args.push(subject);
    let body_trimmed = body.map(str::trim).filter(|s| !s.is_empty());
    if let Some(b) = body_trimmed {
        commit_args.push("-m");
        commit_args.push(b);
    }
    let commit_sha = git_cmd(&repo_root, Some(&temp_idx.0), &commit_args)?
        .trim()
        .to_string();

    // Atomic CAS ref update so concurrent commits are never clobbered.
    match head {
        Some(ref old) => {
            git_cmd(&repo_root, None, &["update-ref", "HEAD", &commit_sha, old])?;
        }
        None => {
            git_cmd(&repo_root, None, &["update-ref", "HEAD", &commit_sha])?;
        }
    }

    // Sync ONLY the committed paths in the real index so unrelated staged/unstaged user edits
    // stay completely intact.
    let mut reset_args: Vec<&str> = vec!["reset", "-q", "HEAD", "--"];
    for p in &selected {
        reset_args.push(p.as_str());
    }
    let _ = git_cmd(&repo_root, None, &reset_args);

    Ok(SelectiveCommitResult {
        commit_sha,
        subject: subject.to_string(),
        committed_paths: selected,
        untouched_dirty_paths: untouched,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selective_commit_preserves_other_staged_and_unstaged_edits() {
        let tmp = std::env::temp_dir().join(format!(
            "spavn-sel-commit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&tmp)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).to_string()
        };

        run(&["init"]);
        run(&["config", "core.fsmonitor", "false"]);
        run(&["config", "user.email", "t@t.dev"]);
        run(&["config", "user.name", "T"]);
        std::fs::write(tmp.join("agent.txt"), "v1\n").unwrap();
        std::fs::write(tmp.join("user_staged.txt"), "u1\n").unwrap();
        std::fs::write(tmp.join("user_unstaged.txt"), "w1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "initial"]);

        // User stages their own file and modifies another unstaged file.
        std::fs::write(tmp.join("user_staged.txt"), "u2\n").unwrap();
        run(&["add", "user_staged.txt"]);
        std::fs::write(tmp.join("user_unstaged.txt"), "w2\n").unwrap();

        // Agent modifies agent.txt.
        std::fs::write(tmp.join("agent.txt"), "v2\n").unwrap();
        let touched = vec![tmp.join("agent.txt").to_string_lossy().to_string()];

        let draft = draft_selective_commit(&tmp, &touched, None).unwrap();
        assert_eq!(draft.selected_paths, vec!["agent.txt"]);
        assert!(draft
            .untouched_dirty_paths
            .contains(&"user_staged.txt".to_string()));
        assert!(draft
            .untouched_dirty_paths
            .contains(&"user_unstaged.txt".to_string()));

        let res =
            execute_selective_commit(&tmp, &touched, None, "feat: update agent", None).unwrap();
        assert_eq!(res.committed_paths, vec!["agent.txt"]);

        // Verify HEAD commit contains ONLY agent.txt!
        let files_in_commit = run(&["show", "--name-only", "--pretty=format:", &res.commit_sha]);
        assert_eq!(files_in_commit.trim(), "agent.txt");

        // Verify user's staged edit is STILL staged and unstaged edit is STILL unstaged!
        let status = run(&["status", "--porcelain"]);
        assert!(
            status.contains("M  user_staged.txt"),
            "user staged file lost: {status}"
        );
        assert!(
            status.contains(" M user_unstaged.txt"),
            "user unstaged file lost: {status}"
        );
        assert!(
            !status.contains("agent.txt"),
            "agent.txt should be clean after selective commit: {status}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
