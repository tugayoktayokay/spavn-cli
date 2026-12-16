//! OMP parity tools that don't need a new subsystem: session context notes/new-context,
//! managed skills, memory retain/recall/reflect/edit/learn, private think, and session goals.
//!
//! Contract-first port: each handler mirrors the corresponding OMP tool's observable behaviour
//! on spavn's storage model (pins/artifacts/session sidecars) and is covered by unit tests.

use super::*;

fn cwd_string(ctx: &ToolContext) -> String {
    ctx.effective_workspace_cwd().to_string_lossy().to_string()
}

pub(crate) fn exec_context_notes(ctx: &ToolContext, args: &Value) -> String {
    let Some(session) = ctx.session_path.as_deref() else {
        return "context_notes error: no active session (session_path unset).".to_string();
    };
    if let Some(raw) = args.get("text") {
        let Some(text) = raw.as_str() else {
            return "context_notes error: `text` must be a string (omit it to read).".to_string();
        };
        return match crate::session::save_session_context_notes(session, text) {
            Ok(bytes) => format!("Context notes saved ({} bytes).", bytes),
            Err(e) => format!("context_notes error: {e}"),
        };
    }
    match crate::session::load_session_context_notes(session) {
        Some(text) => text,
        None => "No context notes are stored for this session.".to_string(),
    }
}

pub(crate) fn exec_new_context(ctx: &mut ToolContext, _args: &Value) -> String {
    ctx.new_context_requested = true;
    "New context window requested; SPAVN will compact after this turn.".to_string()
}

pub(crate) fn exec_manage_skill(_ctx: &mut ToolContext, args: &Value) -> String {
    let action = get_str_alias(args, &["action", "op"]).to_lowercase();
    let name = get_str_alias(args, &["name"]).trim();
    if name.is_empty() {
        return "manage_skill error: missing required `name`.".to_string();
    }
    if action == "delete" {
        return match crate::skills::remove_custom_skill(name) {
            Ok(()) => format!(
                "Deleted managed skill \"{}\".",
                name.trim_start_matches('@')
            ),
            Err(e) => format!("manage_skill error: {e}"),
        };
    }
    if action != "create" && action != "update" {
        return format!(
            "manage_skill error: unknown action `{}` (expected create, update, delete).",
            action
        );
    }
    let description = get_str_alias(args, &["description", "summary"]);
    let body = get_str_alias(args, &["body", "content", "instructions"]);
    if description.trim().is_empty() || body.trim().is_empty() {
        return format!("manage_skill error: `{action}` requires both `description` and `body`.");
    }
    match crate::skills::save_skill_with_description(name, description, body) {
        Ok(path) => {
            let verb = if action == "create" {
                "Created"
            } else {
                "Updated"
            };
            format!(
                "{verb} managed skill \"{}\" ({})",
                name.trim_start_matches('@'),
                path.display()
            )
        }
        Err(e) => format!("manage_skill error: {e}"),
    }
}

fn collect_retain_items(args: &Value) -> Vec<String> {
    let mut items = Vec::new();
    if let Some(arr) = args.get("items").and_then(Value::as_array) {
        for item in arr {
            let text = if let Some(s) = item.as_str() {
                s
            } else {
                item.get("content")
                    .or_else(|| item.get("text"))
                    .or_else(|| item.get("memory"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
            };
            let cleaned = text.trim();
            if !cleaned.is_empty() {
                items.push(cleaned.to_string());
            }
        }
    } else {
        let single = get_str_alias(args, &["content", "text", "memory", "query"]).trim();
        if !single.is_empty() {
            items.push(single.to_string());
        }
    }
    items
}

pub(crate) fn exec_retain(ctx: &mut ToolContext, args: &Value) -> String {
    let items = collect_retain_items(args);
    if items.is_empty() {
        return "retain error: missing `items` (array of memories) or `content`.".to_string();
    }
    let cwd = cwd_string(ctx);
    let mut ids = Vec::new();
    for item in &items {
        let pin = crate::spavn_engine::add_pin(&cwd, item);
        ids.push(pin.id);
    }
    format!(
        "{} memor{} stored (pin {}).",
        ids.len(),
        if ids.len() == 1 { "y" } else { "ies" },
        ids.iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn query_tokens(query: &str) -> Vec<String> {
    query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|w| w.len() >= 2)
        .map(str::to_string)
        .collect()
}

fn score_text(text: &str, tokens: &[String]) -> usize {
    let lower = text.to_lowercase();
    tokens.iter().filter(|t| lower.contains(t.as_str())).count()
}

fn recall_lines(ctx: &ToolContext, query: &str) -> Vec<String> {
    let tokens = query_tokens(query);
    let cwd = cwd_string(ctx);
    let mut hits: Vec<(usize, String)> = Vec::new();
    if tokens.is_empty() {
        for pin in crate::spavn_engine::load_pins(&cwd) {
            hits.push((0, format!("[pin #{}] {}", pin.id, pin.content)));
        }
    } else {
        for pin in crate::spavn_engine::load_pins(&cwd) {
            let score = score_text(&pin.content, &tokens);
            if score > 0 {
                hits.push((score, format!("[pin #{}] {}", pin.id, pin.content)));
            }
        }
        for art in crate::spavn_engine::retrieve_relevant_artifacts(&cwd, query, 5) {
            hits.push((
                1,
                format!(
                    "[artifact {}] ({}): {}",
                    art.ts,
                    art.files.join(", "),
                    art.summary
                ),
            ));
        }
    }
    hits.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    hits.dedup_by(|a, b| a.1 == b.1);
    hits.into_iter().map(|(_, line)| line).collect()
}

pub(crate) fn exec_recall(ctx: &mut ToolContext, args: &Value) -> String {
    let query = get_str_alias(args, &["query", "text", "q"]).trim();
    if query.is_empty() {
        return "recall error: missing required `query`.".to_string();
    }
    let lines = recall_lines(ctx, query);
    if lines.is_empty() {
        return "No relevant memories found.".to_string();
    }
    format!(
        "Found {} relevant memor{}:\n{}",
        lines.len(),
        if lines.len() == 1 { "y" } else { "ies" },
        lines
            .iter()
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

pub(crate) fn exec_reflect(ctx: &mut ToolContext, args: &Value) -> String {
    let query = get_str_alias(args, &["query", "question", "text"]).trim();
    if query.is_empty() {
        return "reflect error: missing required `query`.".to_string();
    }
    let extra = get_str_alias(args, &["context"]).trim();
    let effective = if extra.is_empty() {
        query.to_string()
    } else {
        format!("{query}\n{extra}")
    };
    let lines = recall_lines(ctx, &effective);
    if lines.is_empty() {
        return "No relevant information found to reflect on.".to_string();
    }
    format!(
        "Based on recalled memories:\n{}",
        lines
            .iter()
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

fn parse_memory_id(raw: &str) -> Option<usize> {
    raw.trim()
        .trim_start_matches('#')
        .trim_start_matches("memory#")
        .trim_start_matches("pin#")
        .parse::<usize>()
        .ok()
}

pub(crate) fn exec_memory_edit(ctx: &mut ToolContext, args: &Value) -> String {
    let op = get_str_alias(args, &["op", "action"]).trim().to_lowercase();
    let id_raw = match args.get("id") {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    let Some(id) = parse_memory_id(&id_raw) else {
        return "memory_edit error: missing or invalid `id` (use the pin id from recall)."
            .to_string();
    };
    let cwd = cwd_string(ctx);
    match op.as_str() {
        "update" => {
            let content = get_str_alias(args, &["content", "text", "memory"]).trim();
            if content.is_empty() {
                return "memory_edit error: update requires `content`.".to_string();
            }
            if crate::spavn_engine::update_pin(&cwd, id, content) {
                format!("Memory #{id} updated.")
            } else {
                format!("Memory #{id} was not found.")
            }
        }
        "forget" | "invalidate" | "delete" => {
            if crate::spavn_engine::remove_pin(&cwd, id) {
                format!("Memory #{id} {op}.")
            } else {
                format!("Memory #{id} was not found.")
            }
        }
        other => format!(
            "memory_edit error: unknown op `{}` (expected update, forget, invalidate).",
            other
        ),
    }
}

pub(crate) fn exec_learn(ctx: &mut ToolContext, args: &Value) -> String {
    let memory = get_str_alias(args, &["memory", "content", "text", "lesson"]).trim();
    if memory.is_empty() {
        return "learn error: missing required `memory`.".to_string();
    }
    let cwd = cwd_string(ctx);
    let pin = crate::spavn_engine::add_pin(&cwd, memory);
    let mut out = format!("Lesson stored (pin #{}).", pin.id);
    if let Some(skill) = args.get("skill") {
        let action = get_str_alias(skill, &["action"]).trim().to_lowercase();
        let name = get_str_alias(skill, &["name"]).trim();
        let description = get_str_alias(skill, &["description"]).trim();
        let body = get_str_alias(skill, &["body", "content"]).trim();
        if (action == "create" || action == "update")
            && !name.is_empty()
            && !description.is_empty()
            && !body.is_empty()
        {
            match crate::skills::save_skill_with_description(name, description, body) {
                Ok(_) => {
                    let verb = if action == "create" {
                        "Created"
                    } else {
                        "Updated"
                    };
                    out.push_str(&format!(" {verb} managed skill \"{}\".", name));
                }
                Err(e) => out.push_str(&format!(" Managed skill not written: {e}.")),
            }
        } else {
            out.push_str(" Managed skill skipped: skill requires action/name/description/body.");
        }
    }
    out
}

pub(crate) fn exec_think(_ctx: &mut ToolContext, _args: &Value) -> String {
    "------".to_string()
}

fn read_goal(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_goal(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("goal dir: {e}"))?;
    }
    fs::write(
        path,
        serde_json::to_string_pretty(value).unwrap_or_default(),
    )
    .map_err(|e| format!("goal write: {e}"))
}

fn goal_summary(goal: &Value) -> String {
    let objective = goal.get("objective").and_then(Value::as_str).unwrap_or("");
    let status = goal
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("active");
    let mut out = format!("Goal: {objective}\nStatus: {status}");
    if let Some(budget) = goal.get("token_budget").and_then(Value::as_u64) {
        out.push_str(&format!("\nToken budget: {budget}"));
    }
    out
}

pub(crate) fn exec_goal(ctx: &mut ToolContext, args: &Value) -> String {
    let Some(session) = ctx.session_path.as_deref() else {
        return "goal error: no active session (session_path unset).".to_string();
    };
    let path = crate::session::session_goal_path(session);
    let op = get_str_alias(args, &["op", "action"]).trim().to_lowercase();
    let op = if op.is_empty() { "get" } else { op.as_str() };
    match op {
        "get" => match read_goal(&path) {
            Some(goal) => goal_summary(&goal),
            None => "No active goal.".to_string(),
        },
        "create" => {
            let objective = get_str_alias(args, &["objective", "goal", "text"]).trim();
            if objective.is_empty() {
                return "goal error: `objective` is required for op=create.".to_string();
            }
            let mut goal = json!({
                "objective": objective,
                "status": "active",
                "created_at": crate::spavn_engine::today_ymd(),
            });
            if let Some(budget) = args.get("token_budget").and_then(Value::as_u64) {
                if budget == 0 {
                    return "goal error: token_budget must be a positive integer.".to_string();
                }
                goal["token_budget"] = json!(budget);
            }
            match write_goal(&path, &goal) {
                Ok(()) => goal_summary(&goal),
                Err(e) => format!("goal error: {e}"),
            }
        }
        "pause" | "resume" | "complete" => {
            let Some(mut goal) = read_goal(&path) else {
                return "goal error: no active goal.".to_string();
            };
            goal["status"] = json!(match op {
                "pause" => "paused",
                "resume" => "active",
                _ => "completed",
            });
            match write_goal(&path, &goal) {
                Ok(()) => goal_summary(&goal),
                Err(e) => format!("goal error: {e}"),
            }
        }
        "drop" => {
            if path.exists() {
                let _ = fs::remove_file(&path);
                "Goal dropped.".to_string()
            } else {
                "goal error: no active goal.".to_string()
            }
        }
        other => format!(
            "goal error: unknown op `{other}` (expected create, get, complete, pause, resume, drop)."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_ctx(tag: &str) -> (ToolContext, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "spavn-parity-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut ctx = ToolContext::new(
            AccessMode::Auto,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        ctx.can_prompt = false;
        ctx.session_path = Some(dir.join("session-test.jsonl"));
        (ctx, dir)
    }

    #[test]
    fn context_notes_roundtrip_and_limit() {
        let (ctx, dir) = temp_ctx("notes");
        let empty = exec_context_notes(&ctx, &json!({}));
        assert!(empty.contains("No context notes"));
        let saved = exec_context_notes(&ctx, &json!({"text": "remember the build flag"}));
        assert!(saved.contains("saved"), "{saved}");
        let loaded = exec_context_notes(&ctx, &json!({}));
        assert_eq!(loaded, "remember the build flag");
        let too_big = "x".repeat(20_000);
        let err = exec_context_notes(&ctx, &json!({"text": too_big}));
        assert!(err.contains("limit"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_context_sets_turn_flag() {
        let (mut ctx, dir) = temp_ctx("newctx");
        assert!(!ctx.new_context_requested);
        let out = exec_new_context(&mut ctx, &json!({}));
        assert!(out.contains("New context"));
        assert!(ctx.new_context_requested);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retain_recall_memory_edit_and_reflect_work() {
        let (mut ctx, dir) = temp_ctx("memory");
        let home = dir.join("home");
        crate::test_support::with_spavn_home(&home, || {
            let retained = exec_retain(
                &mut ctx,
                &json!({"items": [{"content": "always run cargo test before push"}]}),
            );
            assert!(retained.contains("stored"), "{retained}");
            let recalled = exec_recall(&mut ctx, &json!({"query": "cargo test push"}));
            assert!(recalled.contains("always run cargo test"), "{recalled}");
            let reflected = exec_reflect(&mut ctx, &json!({"query": "push"}));
            assert!(
                reflected.contains("Based on recalled memories"),
                "{reflected}"
            );
            let cwd = ctx.effective_workspace_cwd().to_string_lossy().to_string();
            let id = crate::spavn_engine::load_pins(&cwd)
                .first()
                .map(|p| p.id)
                .unwrap();
            let updated = exec_memory_edit(
                &mut ctx,
                &json!({"op": "update", "id": id.to_string(), "content": "always run cargo test"}),
            );
            assert!(updated.contains("updated"), "{updated}");
            let forgotten = exec_memory_edit(&mut ctx, &json!({"op": "forget", "id": id}));
            assert!(forgotten.contains("forget"), "{forgotten}");
            let reflected2 = exec_reflect(&mut ctx, &json!({"query": "cargo"}));
            assert!(
                reflected2.contains("No relevant information"),
                "{reflected2}"
            );
        });
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn goal_lifecycle_is_stored_beside_session() {
        let (mut ctx, dir) = temp_ctx("goal");
        assert!(exec_goal(&mut ctx, &json!({"op": "get"})).contains("No active goal"));
        let created = exec_goal(
            &mut ctx,
            &json!({"op": "create", "objective": "finish OMP parity", "token_budget": 5000}),
        );
        assert!(created.contains("finish OMP parity"), "{created}");
        assert!(created.contains("Token budget: 5000"), "{created}");
        let paused = exec_goal(&mut ctx, &json!({"op": "pause"}));
        assert!(paused.contains("paused"), "{paused}");
        let resumed = exec_goal(&mut ctx, &json!({"op": "resume"}));
        assert!(resumed.contains("active"), "{resumed}");
        let completed = exec_goal(&mut ctx, &json!({"op": "complete"}));
        assert!(completed.contains("completed"), "{completed}");
        let dropped = exec_goal(&mut ctx, &json!({"op": "drop"}));
        assert!(dropped.contains("dropped"), "{dropped}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parity_tools_are_registered_and_context_tools_dispatch() {
        let (mut ctx, dir) = temp_ctx("dispatch");
        let names: Vec<String> = tool_definitions()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
            .collect();
        for expected in [
            "context_notes",
            "new_context",
            "wait",
            "manage_skill",
            "retain",
            "recall",
            "reflect",
            "memory_edit",
            "learn",
            "think",
            "goal",
            "ast_edit",
            "security_scan",
            "video_read",
            "github",
            "gitlab",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "missing {expected}: {names:?}"
            );
        }
        let notes = crate::tools::execute_tool(
            &mut ctx,
            "context_notes",
            &json!({"text": "dispatch path"}).to_string(),
        );
        assert!(notes.contains("saved"), "{notes}");
        let read_back = crate::tools::execute_tool(&mut ctx, "context_notes", "{}");
        assert_eq!(read_back, "dispatch path");
        let new_ctx = crate::tools::execute_tool(&mut ctx, "new_context", "{}");
        assert!(new_ctx.contains("New context"));
        assert!(ctx.new_context_requested);
        let think =
            crate::tools::execute_tool(&mut ctx, "think", &json!({"thoughts": "x"}).to_string());
        assert_eq!(think, "------");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_tool_waits_for_background_job() {
        let _env = crate::test_support::lock_env();
        let (mut ctx, dir) = temp_ctx("wait");
        let started = exec_bash(
            &mut ctx,
            &json!({"command": "sleep 0.15; echo WAITED_BY_TOOL", "background": true}),
        );
        let idx = started.find("bg_").expect("background id");
        let job_id: String = started[idx..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let out = crate::tools::execute_tool(
            &mut ctx,
            "wait",
            &json!({"job_id": job_id, "timeout_sec": 10}).to_string(),
        );
        assert!(out.contains("WAITED_BY_TOOL"), "{out}");
        assert!(out.contains("exited"), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn manage_skill_create_update_delete_writes_frontmatter() {
        let (mut ctx, dir) = temp_ctx("skill");
        let home = dir.join("home");
        crate::test_support::with_spavn_home(&home, || {
            let created = exec_manage_skill(
                &mut ctx,
                &json!({"action": "create", "name": "omp-parity", "description": "port parity", "body": "do the thing"}),
            );
            assert!(created.contains("Created managed skill"), "{created}");
            let path = home.join("skills").join("omp-parity.md");
            let content = fs::read_to_string(&path).unwrap();
            assert!(content.contains("description: port parity"), "{content}");
            let updated = exec_manage_skill(
                &mut ctx,
                &json!({"action": "update", "name": "omp-parity", "description": "port parity v2", "body": "do it"}),
            );
            assert!(updated.contains("Updated managed skill"), "{updated}");
            let deleted =
                exec_manage_skill(&mut ctx, &json!({"action": "delete", "name": "omp-parity"}));
            assert!(deleted.contains("Deleted managed skill"), "{deleted}");
            assert!(!path.exists());
        });
        let _ = fs::remove_dir_all(&dir);
    }
}
