//! Unified hook runtime (design phase 3): shell/Python script hooks and the
//! persistent JS/TS extension worker sit behind one trait so tool execution and
//! compaction never branch on backend details.

use serde_json::Value;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct HookResponse {
    pub contexts: Vec<String>,
    pub replacement_input: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct PostHookResult {
    pub content: Option<String>,
    pub contexts: Vec<String>,
}

pub trait HookBackend {
    fn name(&self) -> &'static str;

    /// Fail-closed: `Err(message)` aborts the tool call before execution.
    fn pre_tool(&self, cwd: &Path, tool: &str, args: &Value) -> Result<HookResponse, String>;

    /// Fail-open: hook failures never block the result.
    fn post_tool(&self, cwd: &Path, tool: &str, args: &Value, output: &str) -> PostHookResult;

    /// Returns compaction context contributed by this backend.
    fn compacting(&self, cwd: &Path) -> Vec<String>;
}

pub struct ScriptHookBackend;
pub struct JsWorkerBackend;

impl HookBackend for ScriptHookBackend {
    fn name(&self) -> &'static str {
        "script"
    }

    fn pre_tool(&self, cwd: &Path, tool: &str, args: &Value) -> Result<HookResponse, String> {
        crate::hooks::script_pre_tool(cwd, tool, args)
    }

    fn post_tool(&self, cwd: &Path, tool: &str, args: &Value, output: &str) -> PostHookResult {
        crate::hooks::script_post_tool(cwd, tool, args, output)
    }

    fn compacting(&self, cwd: &Path) -> Vec<String> {
        crate::hooks::script_compacting(cwd)
    }
}

impl HookBackend for JsWorkerBackend {
    fn name(&self) -> &'static str {
        "extension"
    }

    fn pre_tool(&self, cwd: &Path, tool: &str, args: &Value) -> Result<HookResponse, String> {
        if !crate::ext_worker::has_js_extensions(cwd) {
            return Ok(HookResponse::default());
        }
        let payload = serde_json::json!({
            "event": "tool_call",
            "tool": tool,
            "args": args,
            "cwd": cwd.to_string_lossy(),
        });
        match crate::ext_worker::run_js_event(cwd, &payload) {
            Ok(Some(obj)) => {
                if obj.get("block").and_then(Value::as_bool) == Some(true) {
                    let reason = obj
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("blocked by extension");
                    return Err(format!(
                        "[SPAVN HOOK BLOCKED: extension] {}\nThis tool call was rejected by a project extension.",
                        reason
                    ));
                }
                let mut out = HookResponse::default();
                if let Some(input) = obj.get("input").filter(|v| v.is_object()) {
                    out.replacement_input = Some(input.clone());
                }
                if let Some(ctx) = obj.get("additionalContext").and_then(Value::as_str) {
                    let ctx = ctx.trim().to_string();
                    if !ctx.is_empty() {
                        out.contexts.push(ctx);
                    }
                }
                Ok(out)
            }
            Ok(None) => Ok(HookResponse::default()),
            Err(e) => Err(format!(
                "[SPAVN HOOK BLOCKED: extension] {} (fail-closed)",
                e
            )),
        }
    }

    fn post_tool(&self, cwd: &Path, tool: &str, args: &Value, output: &str) -> PostHookResult {
        if !crate::ext_worker::has_js_extensions(cwd) {
            return PostHookResult {
                content: None,
                contexts: Vec::new(),
            };
        }
        let payload = serde_json::json!({
            "event": "tool_result",
            "tool": tool,
            "args": args,
            "output": output,
            "is_error": crate::hooks::looks_like_error(output),
            "cwd": cwd.to_string_lossy(),
        });
        match crate::ext_worker::run_js_event(cwd, &payload) {
            Ok(Some(obj)) => {
                let mut out = PostHookResult {
                    content: None,
                    contexts: Vec::new(),
                };
                if let Some(content) = obj.get("content").and_then(Value::as_str) {
                    out.content = Some(content.to_string());
                }
                for key in ["additionalContext", "additional_context"] {
                    if let Some(ctx) = obj.get(key).and_then(Value::as_str) {
                        let ctx = ctx.trim().to_string();
                        if !ctx.is_empty() && !out.contexts.contains(&ctx) {
                            out.contexts.push(ctx);
                        }
                    }
                }
                out
            }
            _ => PostHookResult {
                content: None,
                contexts: Vec::new(),
            },
        }
    }

    fn compacting(&self, cwd: &Path) -> Vec<String> {
        if !crate::ext_worker::has_js_extensions(cwd) {
            return Vec::new();
        }
        let root = crate::rules::find_project_root(cwd);
        let payload = serde_json::json!({
            "event": "session.compacting",
            "cwd": root.to_string_lossy(),
        });
        match crate::ext_worker::run_js_event(&root, &payload) {
            Ok(Some(obj)) => {
                let text = obj
                    .get("context")
                    .and_then(|v| {
                        if let Some(s) = v.as_str() {
                            Some(s.to_string())
                        } else {
                            v.as_array().map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join("\n\n")
                            })
                        }
                    })
                    .unwrap_or_default();
                let text = text.trim().to_string();
                if text.is_empty() {
                    Vec::new()
                } else {
                    vec![text]
                }
            }
            _ => Vec::new(),
        }
    }
}

pub struct HookRuntime {
    backends: Vec<Box<dyn HookBackend>>,
}

impl Default for HookRuntime {
    fn default() -> Self {
        Self {
            backends: vec![Box::new(ScriptHookBackend), Box::new(JsWorkerBackend)],
        }
    }
}

impl HookRuntime {
    pub fn default_runtime() -> Self {
        Self::default()
    }

    pub fn backend_names(&self) -> Vec<&'static str> {
        self.backends.iter().map(|b| b.name()).collect()
    }

    pub fn pre_tool(
        &self,
        cwd: &Path,
        tool: &str,
        args: &mut Value,
    ) -> Result<Vec<String>, String> {
        let root = crate::rules::find_project_root(cwd);
        if !crate::profile::is_trusted_root(&root) {
            return Ok(Vec::new());
        }
        let mut contexts: Vec<String> = Vec::new();
        for backend in &self.backends {
            let response = backend.pre_tool(cwd, tool, args)?;
            for ctx in response.contexts {
                if !contexts.contains(&ctx) {
                    contexts.push(ctx);
                }
            }
            if let Some(input) = response.replacement_input {
                *args = input;
            }
        }
        Ok(contexts)
    }

    pub fn post_tool(&self, cwd: &Path, tool: &str, args: &Value, output: &str) -> String {
        let root = crate::rules::find_project_root(cwd);
        if !crate::profile::is_trusted_root(&root) {
            return output.to_string();
        }
        let mut current = output.to_string();
        let mut contexts: Vec<String> = Vec::new();
        for backend in &self.backends {
            let res = backend.post_tool(cwd, tool, args, &current);
            if let Some(content) = res.content {
                current = content;
            }
            for ctx in res.contexts {
                if !contexts.contains(&ctx) {
                    contexts.push(ctx);
                }
            }
        }
        if contexts.is_empty() {
            current
        } else {
            current.push_str("\n\n");
            current.push_str(&contexts.join("\n\n"));
            current
        }
    }

    pub fn compacting(&self, cwd: &Path) -> Vec<String> {
        let root = crate::rules::find_project_root(cwd);
        if !crate::profile::is_trusted_root(&root) {
            return Vec::new();
        }
        let mut contexts: Vec<String> = Vec::new();
        let mut total = 0usize;
        for backend in &self.backends {
            for text in backend.compacting(cwd) {
                let text = text.trim().to_string();
                if text.is_empty() || contexts.contains(&text) {
                    continue;
                }
                let remaining = 1500usize.saturating_sub(total);
                if remaining == 0 {
                    break;
                }
                let clipped: String = text.chars().take(remaining).collect();
                total += clipped.chars().count();
                contexts.push(clipped);
            }
        }
        contexts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_runtime_has_script_and_extension_backends() {
        let runtime = HookRuntime::default_runtime();
        assert_eq!(runtime.backend_names(), vec!["script", "extension"]);
    }
}
