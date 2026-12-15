//! `todo` tool — keeps a structured, model-owned task list in the process-wide live-task
//! state that `/todo`, the HUD cards and compaction handoffs already read.

use super::*;
use crate::state::{LiveTaskItem, LiveTaskStatus};

fn parse_status(raw: &str) -> LiveTaskStatus {
    match raw.trim().to_ascii_lowercase().as_str() {
        "in_progress" | "in-progress" | "inprogress" | "active" | "doing" | "started"
        | "running" => LiveTaskStatus::InProgress,
        "done" | "completed" | "complete" | "finished" | "x" | "checked" | "abandoned"
        | "dropped" => LiveTaskStatus::Done,
        _ => LiveTaskStatus::Pending,
    }
}

fn parse_items(val: &Value) -> Vec<LiveTaskItem> {
    let arr = val
        .as_array()
        .cloned()
        .unwrap_or_else(|| match val.as_str() {
            Some(s) => vec![Value::String(s.to_string())],
            None => Vec::new(),
        });
    let mut out = Vec::new();
    for item in arr {
        let (title, status) = match &item {
            Value::String(s) => (s.trim().to_string(), LiveTaskStatus::Pending),
            Value::Object(_) => {
                let title =
                    get_str_alias(&item, &["content", "title", "task", "text", "description"])
                        .trim()
                        .to_string();
                let status = item
                    .get("status")
                    .and_then(Value::as_str)
                    .map(parse_status)
                    .unwrap_or(LiveTaskStatus::Pending);
                (title, status)
            }
            _ => continue,
        };
        if !title.is_empty() {
            out.push(LiveTaskItem { title, status });
        }
    }
    out
}

fn render(tasks: &[LiveTaskItem], note: &str) -> String {
    let done = tasks
        .iter()
        .filter(|t| t.status == LiveTaskStatus::Done)
        .count();
    let mut out = String::new();
    if !note.is_empty() {
        out.push_str(note);
        out.push('\n');
    }
    out.push_str(&format!("Todo list [{}/{}]\n", done, tasks.len()));
    if tasks.is_empty() {
        out.push_str("(empty)");
        return out;
    }
    for (i, t) in tasks.iter().enumerate() {
        let mark = match t.status {
            LiveTaskStatus::Pending => "[ ]",
            LiveTaskStatus::InProgress => "[~]",
            LiveTaskStatus::Done => "[x]",
        };
        out.push_str(&format!("{}. {} {}\n", i + 1, mark, t.title));
    }
    out.trim_end().to_string()
}

fn resolve_target_index(args: &Value, tasks: &[LiveTaskItem]) -> Option<usize> {
    let index = args
        .get("index")
        .or_else(|| args.get("id"))
        .or_else(|| args.get("n"))
        .and_then(|v| {
            v.as_u64()
                .map(|n| n as usize)
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<usize>().ok()))
        });
    if let Some(idx) = index {
        return (idx >= 1 && idx <= tasks.len()).then_some(idx - 1);
    }
    let needle =
        get_str_alias(args, &["task", "content", "title", "text", "target"]).to_lowercase();
    if needle.trim().is_empty() {
        return None;
    }
    tasks
        .iter()
        .position(|t| t.title.to_lowercase() == needle.trim())
        .or_else(|| {
            tasks
                .iter()
                .position(|t| t.title.to_lowercase().contains(needle.trim()))
        })
}

pub(crate) fn exec_todo(_ctx: &mut ToolContext, args: &Value) -> String {
    let op = get_str_alias(args, &["op", "action", "operation", "command"])
        .trim()
        .to_ascii_lowercase();
    let op = if op.is_empty() {
        if args.get("tasks").or_else(|| args.get("items")).is_some() {
            "init".to_string()
        } else {
            "view".to_string()
        }
    } else {
        op
    };
    let mut tasks = crate::state::list_live_tasks();
    match op.as_str() {
        "view" | "list" | "show" | "status" => render(&tasks, ""),
        "init" | "set" | "replace" | "reset" => {
            let items = args
                .get("tasks")
                .or_else(|| args.get("items"))
                .or_else(|| args.get("todos"));
            let Some(items) = items else {
                return "todo error: op='init' requires `tasks` (array of strings or {content,status})."
                    .to_string();
            };
            tasks = parse_items(items);
            crate::state::set_live_tasks(tasks.clone());
            render(&tasks, "Todo list initialized.")
        }
        "append" | "add" | "push" => {
            let mut added = Vec::new();
            if let Some(items) = args.get("tasks").or_else(|| args.get("items")) {
                added.extend(parse_items(items));
            } else {
                let title = get_str_alias(args, &["task", "content", "title", "text"]).trim();
                if !title.is_empty() {
                    added.push(LiveTaskItem {
                        title: title.to_string(),
                        status: LiveTaskStatus::Pending,
                    });
                }
            }
            if added.is_empty() {
                return "todo error: op='append' requires `task` or `tasks`.".to_string();
            }
            tasks.extend(added);
            crate::state::set_live_tasks(tasks.clone());
            render(&tasks, "Todo item(s) added.")
        }
        "start" | "begin" | "in_progress" => {
            let Some(idx) = resolve_target_index(args, &tasks) else {
                return "todo error: op='start' requires `index` or a matching `task`.".to_string();
            };
            tasks[idx].status = LiveTaskStatus::InProgress;
            crate::state::set_live_tasks(tasks.clone());
            render(&tasks, &format!("Started task {}.", idx + 1))
        }
        "done" | "complete" | "finish" => {
            let Some(idx) = resolve_target_index(args, &tasks) else {
                return "todo error: op='done' requires `index` or a matching `task`.".to_string();
            };
            tasks[idx].status = LiveTaskStatus::Done;
            crate::state::set_live_tasks(tasks.clone());
            render(&tasks, &format!("Completed task {}.", idx + 1))
        }
        "reset_status" | "pending" => {
            let Some(idx) = resolve_target_index(args, &tasks) else {
                return "todo error: op='pending' requires `index` or a matching `task`."
                    .to_string();
            };
            tasks[idx].status = LiveTaskStatus::Pending;
            crate::state::set_live_tasks(tasks.clone());
            render(&tasks, &format!("Task {} set back to pending.", idx + 1))
        }
        "rm" | "remove" | "drop" | "delete" => {
            let Some(idx) = resolve_target_index(args, &tasks) else {
                return "todo error: op='rm' requires `index` or a matching `task`.".to_string();
            };
            let removed = tasks.remove(idx);
            crate::state::set_live_tasks(tasks.clone());
            render(&tasks, &format!("Removed task: {}", removed.title))
        }
        "clear" | "reset_tasks" => {
            tasks.clear();
            crate::state::clear_live_tasks();
            render(&tasks, "Todo list cleared.")
        }
        other => format!(
            "todo error: unknown op `{other}`. Supported ops: init, append, start, done, pending, rm, clear, view."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> ToolContext {
        ToolContext::new(
            AccessMode::Sovereign,
            "local".to_string(),
            std::env::temp_dir(),
            crate::spavn_engine::AgentPhase::Code,
        )
    }

    #[test]
    fn todo_ops_drive_live_task_state() {
        let _lock = crate::state::live_task_test_lock();
        crate::state::clear_live_tasks();
        let mut c = ctx();
        let init = exec_todo(
            &mut c,
            &json!({"op": "init", "tasks": ["read code", {"content": "fix bug", "status": "in_progress"}, "run tests"]}),
        );
        assert!(init.contains("Todo list [0/3]"), "{init}");
        assert!(init.contains("[~] fix bug"), "{init}");
        let started = exec_todo(&mut c, &json!({"op": "done", "index": 2}));
        assert!(started.contains("Todo list [1/3]"), "{started}");
        assert!(started.contains("[x] fix bug"), "{started}");
        let appended = exec_todo(&mut c, &json!({"op": "append", "task": "update docs"}));
        assert!(appended.contains("[ ] update docs"), "{appended}");
        let viewed = exec_todo(&mut c, &json!({"op": "view"}));
        assert!(viewed.contains("4. [ ] update docs"), "{viewed}");
        crate::state::clear_live_tasks();
    }
}
