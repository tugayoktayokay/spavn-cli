//! Unified project profile: one place that resolves the project root, trust
//! level, context/rules/hooks/extensions/checks/compaction manifests.
//!
//! Before this module every subsystem (`rules`, `hooks`, `ext_worker`, `verify`,
//! `memory`, `dap`) independently walked directories and re-checked trust. The
//! profile keeps those declarations in one typed snapshot; callers that need
//! script execution still route through `is_trusted_root` so the trust boundary
//! remains single-sourced.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustLevel {
    /// Project scripts (hooks, extensions, checks, DAP adapters) may execute.
    Trusted,
    /// Declarative context/rules still load; executable policy is disabled.
    Untrusted,
}

impl TrustLevel {
    pub fn scripts_enabled(self) -> bool {
        matches!(self, TrustLevel::Trusted)
    }

    pub fn label(self) -> &'static str {
        match self {
            TrustLevel::Trusted => "trusted",
            TrustLevel::Untrusted => "untrusted",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProjectProfile {
    pub cwd: PathBuf,
    pub root: PathBuf,
    pub trust: TrustLevel,
    pub context_files: Vec<PathBuf>,
    pub sticky_rules: Vec<PathBuf>,
    pub rule_count: usize,
    pub rule_names: Vec<String>,
    pub checks: Vec<PathBuf>,
    pub hooks_pre: Vec<PathBuf>,
    pub hooks_post: Vec<PathBuf>,
    pub hooks_compacting: Vec<PathBuf>,
    pub extensions: Vec<PathBuf>,
    pub compaction_context_paths: Vec<String>,
}

/// Trust logic shared by every execution gate.
pub fn trust_level_for_root_in(spavn_home: &Path, root: &Path) -> TrustLevel {
    if let Ok(v) = std::env::var("SPAVN_UNTRUSTED") {
        if matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes") {
            return TrustLevel::Untrusted;
        }
    }
    if let Ok(v) = std::env::var("SPAVN_TRUST_PROJECT") {
        if matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes") {
            return TrustLevel::Trusted;
        }
    }
    let root_abs = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if !root_abs.join(".git").exists() {
        return TrustLevel::Trusted;
    }
    let trust_file = spavn_home.join("trusted-projects");
    let Ok(content) = fs::read_to_string(&trust_file) else {
        return TrustLevel::Untrusted;
    };
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let p = crate::config::expand_user_path(line);
        let p_abs = p.canonicalize().unwrap_or(p);
        if root_abs == p_abs || root_abs.starts_with(&p_abs) {
            return TrustLevel::Trusted;
        }
    }
    TrustLevel::Untrusted
}

pub fn trust_level_for_root(root: &Path) -> TrustLevel {
    trust_level_for_root_in(&crate::config::spavn_dir(), root)
}

pub fn is_trusted_root(root: &Path) -> bool {
    trust_level_for_root(root).scripts_enabled()
}

fn list_files(dir: &Path, allow: fn(&Path) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && allow(p)
                && !p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with('.') || n.ends_with('~'))
                    .unwrap_or(true)
        })
        .collect();
    paths.sort();
    paths
}

fn is_js_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "js" | "mjs" | "cjs" | "ts"))
        .unwrap_or(false)
}

fn is_hook_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "sh" | "bash" | "py" | "js" | "mjs" | "cjs" | "ts"
            )
        })
        .unwrap_or(false)
}

fn is_check_file(_path: &Path) -> bool {
    true
}

fn collect_context_files(cwd: &Path, root: &Path, spavn_home: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_if_file = |p: PathBuf| {
        if p.is_file() && !out.contains(&p) {
            out.push(p);
        }
    };
    for name in ["AGENTS.md", "CLAUDE.md"] {
        push_if_file(spavn_home.join(name));
    }
    for name in [
        ".spavn/AGENTS.md",
        ".omp/AGENTS.md",
        ".claude/CLAUDE.md",
        ".agents/AGENTS.md",
        ".agent/AGENTS.md",
        "AGENTS.md",
        "CLAUDE.md",
    ] {
        push_if_file(spavn_home.join(name));
    }
    let root_abs = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let cwd_abs = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let mut walk = Vec::new();
    let mut cur = cwd_abs.as_path();
    loop {
        walk.push(cur.to_path_buf());
        if cur == root_abs {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        if !parent.starts_with(&root_abs) {
            if root_abs != cur {
                walk.push(root_abs.clone());
            }
            break;
        }
        cur = parent;
    }
    for dir in walk.into_iter().rev() {
        for rel in [
            ".spavn/AGENTS.md",
            ".omp/AGENTS.md",
            ".claude/CLAUDE.md",
            ".agents/AGENTS.md",
            ".agent/AGENTS.md",
            "AGENTS.md",
            "CLAUDE.md",
        ] {
            let p = dir.join(rel);
            if p.is_file() {
                push_if_file(p);
                break;
            }
        }
    }
    out
}

fn collect_sticky_rules(cwd: &Path, root: &Path, spavn_home: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let user = spavn_home.join("RULES.md");
    if user.is_file() {
        out.push(user);
    }
    let root_abs = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let cwd_abs = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let mut cur = cwd_abs;
    loop {
        for rel in [".spavn/RULES.md", ".omp/RULES.md", "RULES.md"] {
            let p = cur.join(rel);
            if p.is_file() {
                out.push(p);
                return out;
            }
        }
        if cur == root_abs {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        if !parent.starts_with(&root_abs) {
            break;
        }
        cur = parent.to_path_buf();
    }
    out
}

fn collect_hook_files(root: &Path, spavn_home: &Path, kind: &str) -> Vec<PathBuf> {
    let mut out = list_files(&root.join(".spavn/hooks").join(kind), is_hook_file);
    let user = spavn_home.join("hooks").join(kind);
    for p in list_files(&user, is_hook_file) {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn collect_extensions(root: &Path, spavn_home: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in [
        root.join(".spavn/extensions"),
        root.join(".spavn/hooks/pre"),
        root.join(".spavn/hooks/post"),
        root.join(".spavn/hooks/compacting"),
        spavn_home.join("extensions"),
        spavn_home.join("hooks/pre"),
        spavn_home.join("hooks/post"),
        spavn_home.join("hooks/compacting"),
    ] {
        for p in list_files(&dir, is_js_file) {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn read_compaction_context_paths(root: &Path) -> Vec<String> {
    let manifest = root.join(".spavn/compaction-context-paths");
    let Ok(raw) = fs::read_to_string(manifest) else {
        return Vec::new();
    };
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

impl ProjectProfile {
    pub fn load(cwd: &Path) -> Self {
        let spavn_home = crate::config::spavn_dir();
        Self::load_in(&spavn_home, cwd)
    }

    pub fn load_in(spavn_home: &Path, cwd: &Path) -> Self {
        let root = crate::rules::find_project_root(cwd);
        let trust = trust_level_for_root_in(spavn_home, &root);
        let rules = crate::rules::discover_rules_in_root(&root);
        let rule_names: Vec<String> = rules.iter().map(|r| r.name.clone()).collect();
        let context_files = collect_context_files(cwd, &root, spavn_home);
        let sticky_rules = collect_sticky_rules(cwd, &root, spavn_home);
        let checks = list_files(&root.join(".spavn/checks"), is_check_file);
        let hooks_pre = collect_hook_files(&root, spavn_home, "pre");
        let hooks_post = collect_hook_files(&root, spavn_home, "post");
        let hooks_compacting = collect_hook_files(&root, spavn_home, "compacting");
        let extensions = collect_extensions(&root, spavn_home);
        let compaction_context_paths = read_compaction_context_paths(&root);
        Self {
            cwd: cwd.to_path_buf(),
            root,
            trust,
            context_files,
            sticky_rules,
            rule_count: rules.len(),
            rule_names,
            checks,
            hooks_pre,
            hooks_post,
            hooks_compacting,
            extensions,
            compaction_context_paths,
        }
    }

    pub fn scripts_enabled(&self) -> bool {
        self.trust.scripts_enabled()
    }

    fn rel_path(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .ok()
            .filter(|rel| !rel.as_os_str().is_empty())
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| path.to_string_lossy().replace('\\', "/"))
    }

    fn bullet_list(&self, items: &[PathBuf], indent: &str) -> String {
        if items.is_empty() {
            return format!("{}(none)", indent);
        }
        items
            .iter()
            .map(|p| format!("{}• {}", indent, self.rel_path(p)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn section_header(title: &str, subtitle: &str) -> String {
        format!(
            "{} {} {}{}{}",
            crate::ansi::CYAN,
            crate::ansi::BOLD,
            title,
            crate::ansi::RESET,
            if subtitle.is_empty() {
                String::new()
            } else {
                format!("  {}", subtitle)
            }
        )
    }

    pub fn rules_report(&self) -> String {
        let mut out = Self::section_header("Rules", &format!("· {} discovered", self.rule_count));
        out.push('\n');
        out.push_str(&format!(
            "{}────────────────────────────────────────────────────────{}\n",
            crate::ansi::DIM,
            crate::ansi::RESET
        ));
        out.push_str("  Rule names\n");
        if self.rule_names.is_empty() {
            out.push_str("    (none)\n");
        } else {
            for name in &self.rule_names {
                out.push_str(&format!("    • {}\n", name));
            }
        }
        out.push_str(&format!(
            "\n  Sticky rules · {}\n{}\n",
            self.sticky_rules.len(),
            self.bullet_list(&self.sticky_rules, "    ")
        ));
        out.push_str(&format!(
            "\n  Context files · {}\n{}\n",
            self.context_files.len(),
            self.bullet_list(&self.context_files, "    ")
        ));
        out.trim_end().to_string()
    }

    pub fn checks_report(&self) -> String {
        let scripts = if self.scripts_enabled() {
            format!("{}enabled{}", crate::ansi::GREEN, crate::ansi::RESET)
        } else {
            format!("{}DISABLED{}", crate::ansi::RED, crate::ansi::RESET)
        };
        format!(
            "{}\n{}────────────────────────────────────────────────────────{}\n  Files\n{}\n  Status  {}  ·  gate: .spavn/checks/* exit-code",
            Self::section_header("Checks", &format!("· {} discovered", self.checks.len())),
            crate::ansi::DIM,
            crate::ansi::RESET,
            self.bullet_list(&self.checks, "    "),
            scripts
        )
    }

    pub fn extensions_report(&self) -> String {
        let scripts = if self.scripts_enabled() {
            format!("{}enabled{}", crate::ansi::GREEN, crate::ansi::RESET)
        } else {
            format!("{}DISABLED{}", crate::ansi::RED, crate::ansi::RESET)
        };
        format!(
            "{}\n{}────────────────────────────────────────────────────────{}\n  Files\n{}\n  Hooks   pre {} · post {} · compacting {}\n  Status  {}",
            Self::section_header(
                "Extensions",
                &format!("· {} discovered", self.extensions.len())
            ),
            crate::ansi::DIM,
            crate::ansi::RESET,
            self.bullet_list(&self.extensions, "    "),
            self.hooks_pre.len(),
            self.hooks_post.len(),
            self.hooks_compacting.len(),
            scripts
        )
    }

    pub fn summary(&self) -> String {
        let mut out = format!(
            "{}{}Project profile{}\n{}────────────────────────────────────────────────────────{}",
            crate::ansi::CYAN,
            crate::ansi::BOLD,
            crate::ansi::RESET,
            crate::ansi::DIM,
            crate::ansi::RESET
        );
        let mut row = |label: &str, value: String| {
            out.push_str(&format!("\n  {:<16} {}", label, value));
        };
        row("cwd", self.cwd.display().to_string());
        row("root", self.root.display().to_string());
        let trust = if self.scripts_enabled() {
            format!(
                "{}trusted{} · scripts enabled",
                crate::ansi::GREEN,
                crate::ansi::RESET
            )
        } else {
            format!(
                "{}UNTRUSTED{} · scripts disabled (add root to ~/.spavn/trusted-projects)",
                crate::ansi::RED,
                crate::ansi::RESET
            )
        };
        row("trust", trust);
        row("rules", format!("{} discovered", self.rule_count));
        let list = |items: &[PathBuf]| -> String {
            if items.is_empty() {
                "(none)".to_string()
            } else {
                items
                    .iter()
                    .map(|p| format!("\n    • {}", self.rel_path(p)))
                    .collect::<String>()
            }
        };
        row("context files", list(&self.context_files));
        row("sticky rules", list(&self.sticky_rules));
        row("checks", list(&self.checks));
        row(
            "hooks",
            format!(
                "pre {} · post {} · compacting {}",
                self.hooks_pre.len(),
                self.hooks_post.len(),
                self.hooks_compacting.len()
            ),
        );
        row("extensions", list(&self.extensions));
        let compaction = if self.compaction_context_paths.is_empty() {
            "(none)".to_string()
        } else {
            self.compaction_context_paths
                .iter()
                .map(|p| format!("\n    • {}", p))
                .collect::<String>()
        };
        row("compaction ctx", compaction);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spavn-profile-{}-{}-{}",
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
    fn git_checkout_requires_explicit_trust_while_plain_dir_is_local() {
        let home = temp_dir("home");
        let repo = temp_dir("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        assert_eq!(trust_level_for_root_in(&home, &repo), TrustLevel::Untrusted);
        fs::write(
            home.join("trusted-projects"),
            format!("# comment\n{}\n", repo.display()),
        )
        .unwrap();
        assert_eq!(trust_level_for_root_in(&home, &repo), TrustLevel::Trusted);

        let plain = temp_dir("plain");
        assert_eq!(trust_level_for_root_in(&home, &plain), TrustLevel::Trusted);
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&plain);
    }

    #[test]
    fn profile_collects_manifest_and_summary() {
        let home = temp_dir("home");
        let proj = temp_dir("proj");
        fs::create_dir_all(proj.join(".git")).unwrap();
        fs::create_dir_all(proj.join(".spavn/rules")).unwrap();
        fs::create_dir_all(proj.join(".spavn/checks")).unwrap();
        fs::create_dir_all(proj.join(".spavn/hooks/pre")).unwrap();
        fs::create_dir_all(proj.join(".spavn/extensions")).unwrap();
        fs::write(proj.join("AGENTS.md"), "rules").unwrap();
        fs::write(proj.join(".spavn/RULES.md"), "sticky").unwrap();
        fs::write(proj.join(".spavn/checks/01-test.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(proj.join(".spavn/hooks/pre/guard.py"), "print('{}')").unwrap();
        fs::write(
            proj.join(".spavn/extensions/ext.mjs"),
            "export default function(){}",
        )
        .unwrap();
        fs::write(
            proj.join(".spavn/rules/rule.md"),
            "---\ncondition: foo\naction: block\n---\nno foo\n",
        )
        .unwrap();
        fs::write(
            proj.join(".spavn/compaction-context-paths"),
            "# comment\ndocs/experiments.md\n",
        )
        .unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join("trusted-projects"),
            format!("{}\n", proj.display()),
        )
        .unwrap();
        let profile = ProjectProfile::load_in(&home, &proj);
        assert_eq!(profile.trust, TrustLevel::Trusted);
        assert!(profile.scripts_enabled());
        assert!(profile
            .context_files
            .iter()
            .any(|p| p.ends_with("AGENTS.md")));
        assert!(profile.sticky_rules.iter().any(|p| p.ends_with("RULES.md")));
        assert!(
            profile.rule_count >= 1,
            "project rule plus builtins must be discovered"
        );
        assert!(profile.checks.iter().any(|p| p.ends_with("01-test.sh")));
        assert!(profile.hooks_pre.iter().any(|p| p.ends_with("guard.py")));
        assert!(profile.extensions.iter().any(|p| p.ends_with("ext.mjs")));
        assert_eq!(
            profile.compaction_context_paths,
            vec!["docs/experiments.md"]
        );
        let summary = profile.summary();
        assert!(summary.contains("trusted"), "{summary}");
        assert!(summary.contains("discovered"), "{summary}");
        assert!(summary.contains("01-test.sh"), "{summary}");
        let rules = profile.rules_report();
        assert!(rules.contains("Name") || rules.contains("names"), "{rules}");
        assert!(rules.contains("• rs-box-leak"), "{rules}");
        let checks = profile.checks_report();
        assert!(checks.contains("• .spavn/checks/01-test.sh"), "{checks}");
        let extensions = profile.extensions_report();
        assert!(
            extensions.contains("• .spavn/extensions/ext.mjs"),
            "{extensions}"
        );
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&proj);
    }
}
