//! Script hook layer — Rust port of OMP's hook event semantics.
//!
//! OMP discovers JS/TS hook factories under `.omp/hooks/pre/*` and
//! `.omp/hooks/post/*` and exposes `tool_call` / `tool_result` /
//! `session.compacting`. Spavn is a single native binary, so the same contract
//! is exposed to executable scripts under:
//!
//! - `.spavn/hooks/pre/*.{sh,bash,py}` — before every tool call
//! - `.spavn/hooks/post/*.{sh,bash,py}` — after every tool call
//! - `.spavn/hooks/compacting/*.{sh,bash,py}` — before context compaction
//! - plus the same directories under `~/.spavn/hooks/`
//!
//! The event payload is JSON on stdin:
//!
//! ```json
//! {"event":"tool_call","tool":"write","args":{"path":"a.kt","content":"..."},"cwd":"/repo"}
//! {"event":"tool_result","tool":"write","args":{...},"output":"...","is_error":false}
//! {"event":"session.compacting","cwd":"/repo"}
//! ```
//!
//! A hook prints a JSON object on stdout:
//!
//! - pre: `{ "block": true, "reason": "..." }`,
//!   `{ "input": { ... } }` (replacement tool args), or
//!   `{ "additionalContext": "..." }`
//! - post: `{ "content": "...", "additionalContext": "..." }`
//! - compacting: `{ "context": "..." }`
//!
//! Exit status semantics follow OMP: a failing/timed-out pre-tool hook is
//! **fail-closed** and blocks the tool call; post-tool/compacting hook errors
//! never block. Multiple pre hooks run in sorted order; the first block wins and
//! discards collected context; input replacements are last-wins and handlers do
//! not observe each other's revisions.
//!
//! Scripts are executed as project-supplied code. Keep repository hooks as
//! trusted as the build scripts a project already runs.

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const HOOK_TIMEOUT_SECS: u64 = 10;
const MAX_HOOK_OUTPUT: usize = 4000;

#[derive(Debug, Clone)]
struct HookScript {
    path: PathBuf,
    label: String,
}

fn collect_scripts(dir: &Path) -> Vec<HookScript> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| {
                        matches!(
                            e.to_ascii_lowercase().as_str(),
                            "sh" | "bash" | "py" | "js" | "mjs" | "cjs" | "ts"
                        )
                    })
                    .unwrap_or(false)
                && !p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with('.') || n.ends_with('~'))
                    .unwrap_or(true)
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let label = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("hook")
                .to_string();
            HookScript { path, label }
        })
        .collect()
}

fn collect_event_scripts(cwd: &Path, kind: &str) -> Vec<HookScript> {
    let mut scripts: Vec<HookScript> = Vec::new();
    for dir in hook_dirs(cwd, kind) {
        for s in collect_scripts(&dir) {
            let is_js = s
                .path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| matches!(e.to_ascii_lowercase().as_str(), "js" | "mjs" | "cjs" | "ts"))
                .unwrap_or(false);
            if !is_js {
                scripts.push(s);
            }
        }
    }
    scripts
}

fn hook_dirs(cwd: &Path, kind: &str) -> Vec<PathBuf> {
    let root = crate::rules::find_project_root(cwd);
    let mut dirs = vec![root.join(".spavn/hooks").join(kind)];
    let user = crate::config::spavn_dir().join("hooks").join(kind);
    if user != dirs[0] {
        dirs.push(user);
    }
    dirs
}

/// Discovers `pi.registerTool` definitions exposed by trusted `.spavn/extensions/*`.
/// Results are cached per project root for the process lifetime.
pub fn extension_tool_definitions(cwd: &Path) -> Vec<Value> {
    crate::ext_worker::extension_tool_definitions(cwd)
}

/// Executes a custom tool registered by a trusted project extension.
/// Returns `None` when no extension registers that tool.
pub fn run_extension_tool(cwd: &Path, tool: &str, args: &Value) -> Option<String> {
    crate::ext_worker::run_extension_tool(cwd, tool, args)
}

/// Executes a slash command registered by a trusted project extension via
/// `pi.registerCommand(name, { handler })`. Returns `None` when no extension
/// owns the command.
pub fn run_extension_command(cwd: &Path, command: &str, args: &str) -> Option<String> {
    crate::ext_worker::run_extension_command(cwd, command, args)
}

#[cfg(test)]
fn runtime_available(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn command_for(script: &HookScript) -> Result<Command, String> {
    let ext = script
        .path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "py" => {
            let mut c = Command::new(crate::config::python_bin());
            c.arg(&script.path);
            Ok(c)
        }
        "sh" | "bash" | "" => {
            let mut c = Command::new(crate::config::bash_bin());
            #[cfg(windows)]
            {
                let clean = crate::guard::strip_windows_verbatim(script.path.clone())
                    .to_string_lossy()
                    .replace('\\', "/");
                c.arg(clean);
            }
            #[cfg(not(windows))]
            {
                c.arg(&script.path);
            }
            Ok(c)
        }
        "js" | "mjs" | "cjs" | "ts" => Err(format!(
            "`{}`: JS/TS scripts run in the persistent extension worker",
            script.label
        )),
        _ => Ok(Command::new(&script.path)),
    }
}

fn run_script(
    script: &HookScript,
    cwd: &Path,
    payload: &Value,
) -> Result<(bool, String, String), String> {
    let mut cmd = command_for(script)?;
    cmd.current_dir(cwd);
    let input = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    match crate::tools::run_command_with_timeout_and_stdin(cmd, HOOK_TIMEOUT_SECS, Some(&input)) {
        Ok((code, out, err, false)) => Ok((
            code == 0,
            String::from_utf8_lossy(&out).trim().to_string(),
            String::from_utf8_lossy(&err).trim().to_string(),
        )),
        Ok((_, _, _, true)) => Err(format!(
            "hook `{}` timed out after {}s",
            script.label, HOOK_TIMEOUT_SECS
        )),
        Err(e) => Err(format!("hook `{}` failed to start: {}", script.label, e)),
    }
}

fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn parse_json_object(stdout: &str) -> Option<Value> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(trimmed)
        .ok()
        .filter(|v| v.is_object())
}

/// Runs pre-tool hooks. On block/timed out/failing hook, returns a blocking
/// message (fail-closed). On success returns additional contexts collected in
/// registration order (deduplicated); `args` is replaced if a hook returned an
/// `input` object (last wins).
pub fn run_pre_tool(cwd: &Path, tool: &str, args: &mut Value) -> Result<Vec<String>, String> {
    crate::hook_runtime::HookRuntime::default_runtime().pre_tool(cwd, tool, args)
}

pub(crate) fn script_pre_tool(
    cwd: &Path,
    tool: &str,
    args: &Value,
) -> Result<crate::hook_runtime::HookResponse, String> {
    let root = crate::rules::find_project_root(cwd);
    if !crate::rules::is_project_trusted_for_execution(&root) {
        return Ok(crate::hook_runtime::HookResponse::default());
    }
    let scripts: Vec<HookScript> = collect_event_scripts(cwd, "pre");
    if scripts.is_empty() {
        return Ok(crate::hook_runtime::HookResponse::default());
    }
    let original_args = args.clone();
    let mut contexts: Vec<String> = Vec::new();
    let mut replacement: Option<Value> = None;
    let payload = json!({
        "event": "tool_call",
        "tool": tool,
        "args": original_args.clone(),
        "cwd": cwd.to_string_lossy(),
    });
    for script in scripts {
        match run_script(&script, cwd, &payload) {
            Ok((true, stdout, _)) => {
                if let Some(obj) = parse_json_object(&stdout) {
                    if obj.get("block").and_then(Value::as_bool) == Some(true) {
                        let reason = obj
                            .get("reason")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("blocked by hook `{}`", script.label));
                        return Err(format!(
                            "[SPAVN HOOK BLOCKED: {}] {}\nThis tool call was rejected by a project hook.",
                            script.label, reason
                        ));
                    }
                    if let Some(input) = obj.get("input").filter(|v| v.is_object()) {
                        replacement = Some(input.clone());
                    }
                    if let Some(ctx) = obj.get("additionalContext").and_then(Value::as_str) {
                        let ctx = ctx.trim().to_string();
                        if !ctx.is_empty() && !contexts.contains(&ctx) {
                            contexts.push(ctx);
                        }
                    }
                } else if !stdout.is_empty() {
                    let ctx = clip(&stdout, MAX_HOOK_OUTPUT);
                    if !contexts.contains(&ctx) {
                        contexts.push(ctx);
                    }
                }
            }
            Ok((false, stdout, stderr)) => {
                let detail = if !stderr.is_empty() { stderr } else { stdout };
                return Err(format!(
                    "[SPAVN HOOK BLOCKED: {}] pre-tool hook exited non-zero (fail-closed):\n{}",
                    script.label,
                    clip(&detail, MAX_HOOK_OUTPUT)
                ));
            }
            Err(e) => {
                return Err(format!(
                    "[SPAVN HOOK BLOCKED: {}] {} (fail-closed)",
                    script.label, e
                ));
            }
        }
    }
    Ok(crate::hook_runtime::HookResponse {
        contexts,
        replacement_input: replacement,
    })
}

pub(crate) fn looks_like_error(output: &str) -> bool {
    let trimmed = output.trim_start();
    trimmed.starts_with("BLOCKED")
        || trimmed.starts_with("User rejected")
        || trimmed.starts_with("Edit error:")
        || trimmed.starts_with("Write error:")
        || trimmed.starts_with("Tool error:")
        || trimmed.starts_with("Unknown tool")
        || trimmed.contains("(exit code 1)")
        || trimmed.contains("(exit code 2)")
        || trimmed.contains("(exit code 12")
}

/// Runs post-tool hooks. A `content` field replaces the tool output; every
/// `additionalContext` is appended outside the raw output, deduplicated in
/// handler order. Hook failures are ignored (never block), matching OMP.
pub fn run_post_tool(cwd: &Path, tool: &str, args: &Value, output: &str) -> String {
    crate::hook_runtime::HookRuntime::default_runtime().post_tool(cwd, tool, args, output)
}

pub(crate) fn script_post_tool(
    cwd: &Path,
    tool: &str,
    args: &Value,
    output: &str,
) -> crate::hook_runtime::PostHookResult {
    let empty = crate::hook_runtime::PostHookResult {
        content: None,
        contexts: Vec::new(),
    };
    let root = crate::rules::find_project_root(cwd);
    if !crate::rules::is_project_trusted_for_execution(&root) {
        return empty;
    }
    let scripts: Vec<HookScript> = collect_event_scripts(cwd, "post");
    if scripts.is_empty() {
        return empty;
    }
    let payload = json!({
        "event": "tool_result",
        "tool": tool,
        "args": args,
        "output": output,
        "is_error": looks_like_error(output),
        "cwd": cwd.to_string_lossy(),
    });
    let mut current = output.to_string();
    let mut contexts: Vec<String> = Vec::new();
    for script in scripts {
        let Ok((ok, stdout, _stderr)) = run_script(&script, cwd, &payload) else {
            continue;
        };
        if !ok {
            continue;
        }
        if let Some(obj) = parse_json_object(&stdout) {
            if let Some(content) = obj.get("content").and_then(Value::as_str) {
                current = content.to_string();
            }
            for key in ["additionalContext", "additional_context"] {
                if let Some(ctx) = obj.get(key).and_then(Value::as_str) {
                    let ctx = ctx.trim().to_string();
                    if !ctx.is_empty() && !contexts.contains(&ctx) {
                        contexts.push(ctx);
                    }
                }
            }
        } else if !stdout.is_empty() {
            let ctx = clip(&stdout, MAX_HOOK_OUTPUT);
            if !contexts.contains(&ctx) {
                contexts.push(ctx);
            }
        }
    }
    crate::hook_runtime::PostHookResult {
        content: if current != output {
            Some(current)
        } else {
            None
        },
        contexts,
    }
}

/// Runs `session.compacting` hooks and returns their context strings.
pub fn run_compacting_hooks(cwd: &Path) -> Vec<String> {
    crate::hook_runtime::HookRuntime::default_runtime().compacting(cwd)
}

pub(crate) fn script_compacting(root: &Path) -> Vec<String> {
    let root = crate::rules::find_project_root(root);
    if !crate::rules::is_project_trusted_for_execution(&root) {
        return Vec::new();
    }
    let scripts: Vec<HookScript> = collect_event_scripts(&root, "compacting");
    if scripts.is_empty() {
        return Vec::new();
    }
    let payload = json!({
        "event": "session.compacting",
        "cwd": root.to_string_lossy(),
    });
    let mut contexts: Vec<String> = Vec::new();
    let mut total = 0usize;
    for script in scripts {
        let Ok((ok, stdout, _)) = run_script(&script, &root, &payload) else {
            continue;
        };
        if !ok || stdout.trim().is_empty() {
            continue;
        }
        let text = if let Some(obj) = parse_json_object(&stdout) {
            obj.get("context")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_default()
        } else {
            stdout
        };
        let text = text.trim().to_string();
        if text.is_empty() || contexts.contains(&text) {
            continue;
        }
        let remaining = 1500usize.saturating_sub(total);
        if remaining == 0 {
            break;
        }
        let clipped = clip(&text, remaining);
        total += clipped.chars().count();
        contexts.push(clipped);
    }
    let _ = total;
    contexts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_project(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spavn-hooks-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".spavn/hooks/pre")).unwrap();
        fs::create_dir_all(dir.join(".spavn/hooks/post")).unwrap();
        fs::create_dir_all(dir.join(".spavn/hooks/compacting")).unwrap();
        dir
    }

    #[test]
    fn pre_hook_blocks_fail_closed_and_removes_nothing() {
        let dir = temp_project("pre-block");
        fs::write(
            dir.join(".spavn/hooks/pre/block.sh"),
            "#!/usr/bin/env bash\ncat >/dev/null\necho '{\"block\":true,\"reason\":\"policy says no\"}'\n",
        )
        .unwrap();
        let mut ctx = crate::tools::ToolContext::new(
            crate::tools::AccessMode::Sovereign,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        let target = dir.join("out.txt");
        let out = crate::tools::execute_tool(
            &mut ctx,
            "write",
            &serde_json::json!({"path": "out.txt", "content": "hello"}).to_string(),
        );
        assert!(out.contains("SPAVN HOOK BLOCKED"), "{out}");
        assert!(out.contains("policy says no"), "{out}");
        assert!(!target.exists(), "blocked write must not touch disk");

        // failing pre hook also blocks (fail-closed)
        fs::write(
            dir.join(".spavn/hooks/pre/block.sh"),
            "#!/usr/bin/env bash\ncat >/dev/null\necho boom >&2\nexit 7\n",
        )
        .unwrap();
        let out2 = crate::tools::execute_tool(
            &mut ctx,
            "write",
            &serde_json::json!({"path": "out.txt", "content": "hello"}).to_string(),
        );
        assert!(out2.contains("SPAVN HOOK BLOCKED"), "{out2}");
        assert!(out2.contains("boom"), "{out2}");
        assert!(!target.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_hook_can_replace_input_and_post_hook_adds_context() {
        let dir = temp_project("replace");
        fs::write(
            dir.join(".spavn/hooks/pre/rewrite.py"),
            "import json, sys\ndata = json.load(sys.stdin)\nprint(json.dumps({'input': {'path': data['args']['path'], 'content': 'hello from hook'}}))\n",
        )
        .unwrap();
        fs::write(
            dir.join(".spavn/hooks/pre/warn.sh"),
            "#!/usr/bin/env bash\ncat >/dev/null\necho '{\"additionalContext\":\"pre-note\"}'\n",
        )
        .unwrap();
        fs::write(
            dir.join(".spavn/hooks/post/note.sh"),
            "#!/usr/bin/env bash\ncat >/dev/null\necho '{\"additionalContext\":\"post-note\"}'\n",
        )
        .unwrap();
        let mut ctx = crate::tools::ToolContext::new(
            crate::tools::AccessMode::Sovereign,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        let out = crate::tools::execute_tool(
            &mut ctx,
            "write",
            &serde_json::json!({"path": "out.txt", "content": "original"}).to_string(),
        );
        assert!(out.starts_with("Successfully wrote"), "{out}");
        assert!(out.contains("pre-note"), "{out}");
        assert!(out.contains("post-note"), "{out}");
        assert_eq!(
            fs::read_to_string(dir.join("out.txt")).unwrap(),
            "hello from hook"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn js_extension_host_runs_tool_call_handler() {
        if !runtime_available("bun") && !runtime_available("node") {
            return;
        }
        let dir = temp_project("ext");
        fs::create_dir_all(dir.join(".spavn/extensions")).unwrap();
        fs::write(
            dir.join(".spavn/extensions/guard.mjs"),
            "export default function(pi) {\n  pi.on('tool_call', (event) => {\n    if (event.tool === 'write' && String(event.args.path || '').endsWith('.secret')) {\n      return { block: true, reason: 'ext-says-no' };\n    }\n    return { additionalContext: 'ext-note' };\n  });\n}\n",
        )
        .unwrap();
        let mut args = json!({"path": "x.secret", "content": "hi"});
        let err = run_pre_tool(&dir, "write", &mut args).unwrap_err();
        assert!(err.contains("ext-says-no"), "{err}");
        let mut ok_args = json!({"path": "x.txt", "content": "hi"});
        let ctx = run_pre_tool(&dir, "write", &mut ok_args).unwrap();
        assert!(ctx.iter().any(|c| c == "ext-note"), "{ctx:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn js_extension_registers_and_executes_custom_tool() {
        if !runtime_available("bun") && !runtime_available("node") {
            return;
        }
        let dir = temp_project("ext-tool");
        fs::create_dir_all(dir.join(".spavn/extensions")).unwrap();
        fs::write(
            dir.join(".spavn/extensions/tools.mjs"),
            "export default function(pi) {\n  const z = pi.zod;\n  pi.registerTool({\n    name: 'hello_ext',\n    description: 'greet someone',\n    parameters: z.object({ name: z.string() }),\n    execute: async (_id, args) => ({ content: [{ type: 'text', text: 'hello ' + args.name }] }),\n  });\n}\n",
        )
        .unwrap();
        let tools = extension_tool_definitions(&dir);
        assert!(tools.iter().any(|t| t["name"] == "hello_ext"), "{tools:?}");
        assert_eq!(
            tools[0]["parameters"]["properties"]["name"]["type"],
            "string"
        );
        let mut ctx = crate::tools::ToolContext::new(
            crate::tools::AccessMode::Sovereign,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        let out =
            crate::tools::execute_tool(&mut ctx, "hello_ext", &json!({"name": "Neo"}).to_string());
        assert_eq!(out, "hello Neo");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compacting_hook_contributes_context() {
        let dir = temp_project("compact");
        fs::write(
            dir.join(".spavn/hooks/compacting/ctx.sh"),
            "#!/usr/bin/env bash\ncat >/dev/null\necho '{\"context\":\"## Hook deneyi\\n- Sonuç: RET\"}'\n",
        )
        .unwrap();
        let contexts = run_compacting_hooks(&dir);
        assert_eq!(contexts.len(), 1, "{contexts:?}");
        assert!(contexts[0].contains("Sonuç: RET"), "{contexts:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
