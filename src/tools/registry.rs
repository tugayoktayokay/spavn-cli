//! Tool registry and outcome contract (design phase 2).
//!
//! `ToolSpec` is the single metadata shape shared by built-in tools, MCP tools and
//! project extension tools (`pi.registerTool`). `ToolOutcome` is the typed result
//! the pipeline returns; `execute_tool` keeps its `String` signature for callers
//! while delegating to `execute_tool_pipeline`, which returns `ToolOutcome`.

use serde_json::Value;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolSource {
    Builtin,
    Mcp,
    Extension,
}

impl ToolSource {
    pub fn label(self) -> &'static str {
        match self {
            ToolSource::Builtin => "builtin",
            ToolSource::Mcp => "mcp",
            ToolSource::Extension => "extension",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub source: ToolSource,
    pub parameters: Value,
}

#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub text: String,
    pub source: ToolSource,
    /// Set when the policy layer rejected the call before execution (phase lock,
    /// malformed arguments, pre-hook block, unknown tool).
    pub blocked: bool,
}

impl ToolOutcome {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            source: ToolSource::Builtin,
            blocked: false,
        }
    }

    pub fn with_source(mut self, source: ToolSource) -> Self {
        self.source = source;
        self
    }

    pub fn blocked(text: impl Into<String>, source: ToolSource) -> Self {
        Self {
            text: text.into(),
            source,
            blocked: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ToolRegistry {
    specs: Vec<ToolSpec>,
}

fn parse_specs(defs: &Value, source: ToolSource, out: &mut Vec<ToolSpec>) {
    let Some(items) = defs.as_array() else {
        return;
    };
    for item in items {
        let function = item.get("function").unwrap_or(item);
        let Some(name) = function.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name.trim().is_empty() {
            continue;
        }
        let src = if name.starts_with("mcp__") {
            ToolSource::Mcp
        } else {
            source
        };
        let description = function
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let parameters = function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| Value::Object(Default::default()));
        out.push(ToolSpec {
            name: name.to_string(),
            description,
            source: src,
            parameters,
        });
    }
}

impl ToolRegistry {
    /// Builds the registry for a workspace: built-in schema + trusted project
    /// extension tools. Extension tool names shadow nothing: duplicates are skipped
    /// so a project cannot override a built-in tool.
    pub fn load(cwd: &Path) -> Self {
        let mut specs = Vec::new();
        parse_specs(
            &crate::tools::tool_definitions(),
            ToolSource::Builtin,
            &mut specs,
        );
        let ext = crate::hooks::extension_tool_definitions(cwd);
        let mut ext_specs = Vec::new();
        parse_specs(&Value::Array(ext), ToolSource::Extension, &mut ext_specs);
        for spec in ext_specs {
            if !specs.iter().any(|s| s.name == spec.name) {
                specs.push(spec);
            }
        }
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs.dedup_by(|a, b| a.name == b.name);
        Self { specs }
    }

    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    pub fn find(&self, name: &str) -> Option<&ToolSpec> {
        self.specs.iter().find(|s| s.name == name)
    }

    pub fn count_by_source(&self, source: ToolSource) -> usize {
        self.specs.iter().filter(|s| s.source == source).count()
    }

    pub fn summary(&self) -> String {
        let names: Vec<&str> = self.specs.iter().map(|s| s.name.as_str()).collect();
        format!(
            "tools: {} total ({} builtin, {} mcp, {} extension)\n  {}\n",
            self.specs.len(),
            self.count_by_source(ToolSource::Builtin),
            self.count_by_source(ToolSource::Mcp),
            self.count_by_source(ToolSource::Extension),
            names.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spavn-registry-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn registry_loads_builtin_tools_and_classifies_sources() {
        let dir = temp_dir("builtin");
        let registry = ToolRegistry::load(&dir);
        assert!(registry.find("read").is_some(), "read must be registered");
        assert!(registry.find("edit").is_some(), "edit must be registered");
        assert_eq!(
            registry.find("read").map(|s| s.source),
            Some(ToolSource::Builtin)
        );
        assert!(
            registry.count_by_source(ToolSource::Builtin) >= 10,
            "expected builtin tools, got {:?}",
            registry.specs().len()
        );
        assert!(registry.summary().contains("total"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pipeline_returns_blocked_outcome_for_locked_plan_mutation() {
        let dir = temp_dir("pipeline");
        let mut ctx = crate::tools::ToolContext::new(
            crate::tools::AccessMode::Sovereign,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Plan,
        );
        let outcome = crate::tools::execute_tool_pipeline(
            &mut ctx,
            "write",
            r#"{"path":"a.txt","content":"x"}"#,
        );
        assert!(outcome.blocked, "{:?}", outcome);
        assert!(outcome.text.contains("READ-ONLY PHASE"), "{}", outcome.text);
        let read = ToolRegistry::load(&dir);
        assert_eq!(read.find("read").unwrap().source, ToolSource::Builtin);
        let _ = fs::remove_dir_all(&dir);
    }
}
