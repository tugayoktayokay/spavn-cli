//! `checkpoint` / `rewind` tools: workspace snapshots via tar, stored per project under
//! `~/.spavn/checkpoints/<slug>/`. `rewind` first records a safety checkpoint, then restores
//! the workspace to the requested snapshot (preserving `.git`, `.spavn`, `target`, `node_modules`).

use super::*;

fn checkpoints_dir(root: &Path) -> PathBuf {
    crate::config::spavn_dir()
        .join("checkpoints")
        .join(crate::spavn_engine::project_slug(&root.to_string_lossy()))
}

fn stamp_id() -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("cp-{stamp}")
}

fn create_archive(root: &Path, dir: &Path, id: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("checkpoint dir: {e}"))?;
    let archive = dir.join(format!("{id}.tar.gz"));
    let status = Command::new("tar")
        .args([
            "-czf",
            &archive.to_string_lossy(),
            "-C",
            &root.to_string_lossy(),
            "--exclude=./.git",
            "--exclude=./target",
            "--exclude=./node_modules",
            "--exclude=./.spavn",
            ".",
        ])
        .output()
        .map_err(|e| format!("tar unavailable: {e}"))?;
    if !status.status.success() {
        let _ = std::fs::remove_file(&archive);
        return Err(format!(
            "checkpoint tar failed: {}",
            String::from_utf8_lossy(&status.stderr).trim()
        ));
    }
    Ok(archive)
}

fn list_archives(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.ends_with(".tar.gz"))
                    .unwrap_or(false)
        })
        .collect();
    out.sort();
    out
}

fn remove_entry(path: &Path) {
    if path.is_dir() {
        let _ = std::fs::remove_dir_all(path);
    } else {
        let _ = std::fs::remove_file(path);
    }
}

fn restore_archive(root: &Path, archive: &Path) -> Result<(), String> {
    if !archive.exists() {
        return Err(format!("checkpoint not found: {}", archive.display()));
    }
    let preserve = [".git", ".spavn", "target", "node_modules"];
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if preserve.contains(&name_s.as_ref()) {
                continue;
            }
            remove_entry(&entry.path());
        }
    }
    let out = Command::new("tar")
        .args([
            "-xzf",
            &archive.to_string_lossy(),
            "-C",
            &root.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("tar unavailable: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "rewind tar failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn resolve_archive(dir: &Path, id: &str) -> Option<PathBuf> {
    let archives = list_archives(dir);
    if id.trim().is_empty() || id.trim().eq_ignore_ascii_case("latest") {
        return archives.last().cloned();
    }
    let want = id.trim();
    archives
        .iter()
        .rev()
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.contains(want))
                .unwrap_or(false)
        })
        .cloned()
}

pub(crate) fn exec_checkpoint(ctx: &mut ToolContext, args: &Value) -> String {
    let root = ctx.effective_workspace_cwd();
    let dir = checkpoints_dir(&root);
    let op = get_str_alias(args, &["op", "action", "command"])
        .trim()
        .to_ascii_lowercase();
    match op.as_str() {
        "" | "create" | "save" | "snapshot" => {
            let id = args
                .get("id")
                .or_else(|| args.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.replace(['/', '\\', ' '], "-"))
                .unwrap_or_else(stamp_id);
            match create_archive(&root, &dir, &id) {
                Ok(p) => format!("Checkpoint saved: {} ({})", id, p.display()),
                Err(e) => format!("checkpoint error: {e}"),
            }
        }
        "list" => {
            let items = list_archives(&dir);
            if items.is_empty() {
                return "No checkpoints for this project.".to_string();
            }
            let mut out = String::from("Checkpoints:\n");
            for p in items.iter().rev() {
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("?")
                    .trim_end_matches(".tar.gz");
                let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                out.push_str(&format!("- {} ({} bytes)\n", name, size));
            }
            out.trim_end().to_string()
        }
        "delete" | "rm" => {
            let id = get_str_alias(args, &["id", "name"]);
            let Some(p) = resolve_archive(&dir, id) else {
                return format!("checkpoint error: no checkpoint matching `{id}`.");
            };
            let _ = std::fs::remove_file(&p);
            format!("Checkpoint deleted: {}", p.display())
        }
        other => {
            format!("checkpoint error: unknown op `{other}`. Supported: create, list, delete.")
        }
    }
}

pub(crate) fn exec_rewind(ctx: &mut ToolContext, args: &Value) -> String {
    let root = ctx.effective_workspace_cwd();
    let dir = checkpoints_dir(&root);
    let id = get_str_alias(args, &["id", "name", "checkpoint"]);
    let Some(archive) = resolve_archive(&dir, id) else {
        let hint = if id.trim().is_empty() {
            "latest"
        } else {
            id.trim()
        };
        return format!("rewind error: no checkpoint matching `{hint}`.");
    };
    // Keep a safety snapshot of the state being replaced.
    let safety_id = format!("pre-rewind-{}", stamp_id());
    let _ = create_archive(&root, &dir, &safety_id);
    match restore_archive(&root, &archive) {
        Ok(()) => format!(
            "Rewound workspace to {} (safety checkpoint: {})",
            archive
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("checkpoint"),
            safety_id
        ),
        Err(e) => format!("rewind error: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_and_rewind_restore_workspace() {
        let _env_guard = crate::test_support::lock_env();
        let root = std::env::temp_dir().join(format!(
            "spavn-cp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(root.join("sub"));
        let _ = std::fs::write(root.join("a.txt"), "one\n");
        let _ = std::fs::write(root.join("sub/b.txt"), "two\n");
        let mut ctx = ToolContext::new(
            AccessMode::Sovereign,
            "local".to_string(),
            root.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        let saved = exec_checkpoint(&mut ctx, &json!({"op": "create", "id": "test"}));
        assert!(saved.contains("Checkpoint saved: test"), "{saved}");
        let _ = std::fs::write(root.join("a.txt"), "changed\n");
        let _ = std::fs::remove_file(root.join("sub/b.txt"));
        let _ = std::fs::write(root.join("extra.txt"), "new\n");
        let rew = exec_rewind(&mut ctx, &json!({"id": "test"}));
        assert!(rew.contains("Rewound workspace"), "{rew}");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("sub/b.txt")).unwrap(),
            "two\n"
        );
        assert!(!root.join("extra.txt").exists());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(checkpoints_dir(&root));
    }
}
