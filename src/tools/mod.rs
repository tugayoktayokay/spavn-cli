pub mod archive;
pub mod browser;
pub mod checkpoint;
pub mod dap;
pub mod desktop;
pub mod digest;
pub mod edit;
pub mod eval;
pub mod find;
pub mod forge;
pub mod lsp;
pub mod mcp_subagent;
pub mod media;
pub mod parity;
pub mod read;
pub mod registry;
pub mod schema;
pub mod search;
pub mod security;
pub mod shell;
pub mod subagent;
#[cfg(test)]
mod tests;
pub mod todo;
pub mod web;
pub mod web_search;
#[cfg(windows)]
pub mod win_sandbox;
pub mod yield_tool;

pub(crate) use archive::*;
pub(crate) use browser::*;
pub(crate) use checkpoint::*;
pub(crate) use dap::*;
pub(crate) use desktop::*;
pub(crate) use digest::*;
pub(crate) use edit::*;
pub use edit::{
    build_live_project_signatures, check_unfinished_placeholders, find_manifest_dir_for_gate,
    has_compiler_or_test_error_signature, is_verification_shell_command,
    run_project_verification_gate,
};
pub(crate) use eval::*;
pub(crate) use find::*;
pub(crate) use forge::*;
pub(crate) use mcp_subagent::*;
pub(crate) use media::*;
pub(crate) use parity::*;
pub(crate) use read::*;
pub use schema::{
    tool_definitions, tool_definitions_for_phase, tool_definitions_for_turn,
    tool_definitions_for_turn_with_session, tool_definitions_for_turn_with_session_in,
};
pub(crate) use search::*;
pub(crate) use security::*;
pub(crate) use shell::*;
pub use shell::{
    handle_bg_job_slash, list_bg_jobs, pop_completed_bg_notifications, BgJobCompletionNotice,
    BgJobEntry,
};
pub(crate) use subagent::*;
pub(crate) use todo::*;
pub(crate) use web::*;

use crate::approval::ApprovalAnswer;
use crate::config::{expand_user_path, home_dir, load_user_config};
use crate::guard::{assess_shell_command, PathPolicy, PathRisk, ShellRisk};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

pub(crate) const CYAN: &str = "\x1b[36m";
pub(crate) const YELLOW: &str = "\x1b[33m";
pub(crate) const RESET: &str = "\x1b[0m";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessMode {
    Safe,
    Auto,
    Sovereign,
}

impl AccessMode {
    pub fn badge(&self) -> &'static str {
        match self {
            AccessMode::Safe => {
                crate::config::tr_en("🔒 SAFE (Her Adımda Onay)", "🔒 SAFE (Ask Every Step)")
            }
            AccessMode::Auto => {
                crate::config::tr_en("⚡ AUTO (Akıllı Onay)", "⚡ AUTO (Smart Approval)")
            }
            AccessMode::Sovereign => crate::config::tr_en(
                "🔥 SOVEREIGN (Tam Otonom)",
                "🔥 SOVEREIGN (Full Autonomous)",
            ),
        }
    }

    pub fn short_badge(&self) -> &'static str {
        match self {
            AccessMode::Safe => "🔒 SAFE",
            AccessMode::Auto => "⚡ AUTO",
            AccessMode::Sovereign => "🔥 SOVEREIGN",
        }
    }

    pub fn next(&self) -> Self {
        match self {
            AccessMode::Safe => AccessMode::Auto,
            AccessMode::Auto => AccessMode::Sovereign,
            AccessMode::Sovereign => AccessMode::Safe,
        }
    }

    pub fn parse_alias(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "safe" | "1" | "ask" => Some(AccessMode::Safe),
            "auto" | "2" | "default" | "normal" => Some(AccessMode::Auto),
            "sovereign" | "3" | "full" | "god" | "yolo" => Some(AccessMode::Sovereign),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UndoSnapshot {
    pub target: String,
    pub previous_content: Option<String>,
    pub description: String,
}

/// Last read of a file: mtime, start line, end line, multi-range spans, tool step.
type ReadRecord = (
    std::time::SystemTime,
    Option<usize>,
    Option<usize>,
    Option<Vec<LineSpan>>,
    usize,
);

#[derive(Clone)]
pub struct ToolContext {
    pub access: AccessMode,
    pub default_host: String,
    pub undo_stack: Vec<UndoSnapshot>,
    pub read_mtimes: std::collections::HashMap<String, std::time::SystemTime>,
    pub read_hashes: std::collections::HashMap<String, u64>,
    pub read_ranges: std::collections::HashMap<String, ReadRecord>,
    pub tool_step_counter: usize,
    pub current_model: String,
    pub current_prompt: String,
    pub phase: crate::spavn_engine::AgentPhase,
    pub policy: PathPolicy,
    pub last_cwd: PathBuf,
    /// terminal (the desktop webview) swaps in its own card without touching the gate logic.
    pub approver: Arc<dyn crate::approval::Approver>,
    /// False for workers with no terminal behind them (sub-agents). An approval prompt needs a
    /// human, so a context that cannot ask must decide on policy alone instead of hanging or
    /// silently answering "no" on every call.
    pub can_prompt: bool,
    /// When true (`--sandbox` / `SPAVN_SANDBOX=1`), local shell/script commands run inside an
    /// OS sandbox (macOS `sandbox-exec` / Linux `bwrap`) with provider API keys scrubbed from env.
    pub sandbox: bool,
    /// Monotonic set of optional tool names unlocked for local models during this session.
    /// Keeping unlocked tools sticky prevents KV-prefix cache invalidation between turns.
    pub unlocked_local_tools: std::collections::BTreeSet<String>,
    /// Shell actions the human explicitly declined in this session. Shared across cloned
    /// contexts so a denied target cannot be rerouted through another command form.
    pub denied_shell_actions: Arc<std::sync::Mutex<Vec<crate::guard::DeniedShellAction>>>,
    /// Active session JSONL path; session-scoped tools (context_notes, new_context, goal)
    /// store their sidecars next to it.
    pub session_path: Option<PathBuf>,
    /// Set by `new_context` and consumed by the REPL after the current turn finishes.
    pub new_context_requested: bool,
}

pub(crate) fn fnv1a_hash64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

impl ToolContext {
    pub fn new(
        access: AccessMode,
        default_host: String,
        workspace_root: PathBuf,
        phase: crate::spavn_engine::AgentPhase,
    ) -> Self {
        let policy = PathPolicy::new(&workspace_root);
        let last_cwd = policy.cwd.clone();
        Self {
            access,
            default_host,
            phase,
            undo_stack: Vec::new(),
            read_mtimes: std::collections::HashMap::new(),
            read_hashes: std::collections::HashMap::new(),
            read_ranges: std::collections::HashMap::new(),
            tool_step_counter: 0,
            current_model: "default".to_string(),
            current_prompt: String::new(),
            policy,
            last_cwd,
            approver: crate::approval::terminal(),
            can_prompt: true,
            sandbox: false,
            unlocked_local_tools: std::collections::BTreeSet::new(),
            denied_shell_actions: Arc::new(std::sync::Mutex::new(Vec::new())),
            session_path: None,
            new_context_requested: false,
        }
    }

    fn is_last_cwd_within_workspace(&self) -> bool {
        if !self.last_cwd.is_dir() {
            return false;
        }
        let ws = self
            .policy
            .cwd
            .canonicalize()
            .unwrap_or_else(|_| self.policy.cwd.clone());
        let cur = self
            .last_cwd
            .canonicalize()
            .unwrap_or_else(|_| self.last_cwd.clone());
        cur.starts_with(&ws)
    }

    /// Effective workspace root for path-sandbox policy and project-level checks.
    /// When `bash` `cd`s into a subdirectory of `policy.cwd` (e.g. `backend/`), keep the
    /// workspace root anchored at `policy.cwd` so sibling paths (`deploy/`, `frontend/`)
    /// remain in-scope. When `bash` `cd`s to an external directory outside `policy.cwd`,
    /// follow `last_cwd`.
    pub fn effective_workspace_cwd(&self) -> PathBuf {
        if self.last_cwd.is_dir() && !self.is_last_cwd_within_workspace() {
            self.last_cwd.clone()
        } else {
            self.policy.cwd.clone()
        }
    }

    pub fn resolve_local_path(&self, raw_path: &str) -> PathBuf {
        let expanded = expand_tilde(raw_path);
        if expanded.is_absolute() {
            return expanded;
        }
        if self.is_last_cwd_within_workspace() {
            let ws_candidate = self.policy.cwd.join(&expanded);
            if ws_candidate.exists() {
                return ws_candidate;
            }
            let sub_candidate = self.last_cwd.join(&expanded);
            if sub_candidate.exists() {
                return sub_candidate;
            }
            // For new files (e.g. `write("backend/new.py")`), prefer workspace root if its
            // parent directory already exists under `policy.cwd` to avoid `backend/backend/...`.
            if ws_candidate
                .parent()
                .map(|p| p != self.policy.cwd && p.is_dir())
                .unwrap_or(false)
            {
                return ws_candidate;
            }
            ws_candidate
        } else if self.last_cwd.is_dir() {
            let sub_candidate = self.last_cwd.join(&expanded);
            if sub_candidate.exists() {
                return sub_candidate;
            }
            let ws_candidate = self.policy.cwd.join(&expanded);
            if ws_candidate.exists() {
                return ws_candidate;
            }
            sub_candidate
        } else {
            self.policy.cwd.join(expanded)
        }
    }
    pub fn resolve_target_arg(&self, raw_path: &str) -> String {
        if split_remote_prefix(raw_path).is_some() {
            raw_path.to_string()
        } else if self.default_host != "local" && !self.default_host.is_empty() {
            format!("{}:{}", self.default_host, raw_path)
        } else {
            self.resolve_local_path(raw_path)
                .to_string_lossy()
                .to_string()
        }
    }

    pub fn apply_default_host(&self, raw_path: &str) -> String {
        if split_remote_prefix(raw_path).is_some() {
            return raw_path.to_string();
        }
        if self.default_host == "local" || self.default_host.is_empty() {
            return raw_path.to_string();
        }
        format!("{}:{}", self.default_host, raw_path)
    }

    fn enforce_path(&mut self, raw_path: &str, write: bool, verb: &str) -> Result<(), String> {
        let mut policy = self.policy.clone();
        policy.cwd = self.effective_workspace_cwd();
        match policy.check(raw_path, write) {
            PathRisk::Allow => Ok(()),
            PathRisk::Deny { reason } => Err(format!(
                "BLOCKED by SPAVN Path Sandbox: {} ({} — {})",
                reason, verb, raw_path
            )),
            PathRisk::Ask {
                reason,
                even_sovereign,
            } => {
                // `even_sovereign` marks secret material (`.ssh`, `.aws`, `secrets.env`, keychains).
                // Dropping it here meant SOVEREIGN — the default mode — returned private keys to
                // the model with no prompt at all. SOVEREIGN waives ordinary questions, never these.
                if !even_sovereign && self.access == AccessMode::Sovereign {
                    return Ok(());
                }
                if prompt_user_approval(self, &format!("{} — {}", reason, verb), raw_path) {
                    Ok(())
                } else {
                    Err(format!(
                        "BLOCKED by SPAVN Path Sandbox: user did not approve ({} — {})",
                        verb, raw_path
                    ))
                }
            }
        }
    }

    pub fn record_file_mtime(&mut self, raw_path: &str) {
        if split_remote_prefix(raw_path).is_some() {
            return;
        }
        let path = self.resolve_local_path(raw_path);
        if let Ok(meta) = fs::metadata(&path) {
            if let Ok(mtime) = meta.modified() {
                let key = path.to_string_lossy().to_string();
                self.read_mtimes.insert(key.clone(), mtime);
                if meta.len() <= 4 * 1024 * 1024 {
                    if let Ok(bytes) = fs::read(&path) {
                        self.read_hashes.insert(key.clone(), fnv1a_hash64(&bytes));
                    }
                }
                self.read_ranges.remove(&key);
            }
        }
    }

    pub fn is_external_stale_version(&self, raw_path: &str) -> bool {
        if split_remote_prefix(raw_path).is_some() {
            return false;
        }
        let path = self.resolve_local_path(raw_path);
        let key = path.to_string_lossy().to_string();
        let canon_key = fs::canonicalize(&path)
            .ok()
            .map(|p| p.to_string_lossy().to_string());
        let recorded_hash = self
            .read_hashes
            .get(&key)
            .or_else(|| canon_key.as_ref().and_then(|k| self.read_hashes.get(k)))
            .or_else(|| {
                canon_key.as_ref().and_then(|ck| {
                    self.read_hashes.iter().find_map(|(k, v)| {
                        if let Ok(c) = fs::canonicalize(k) {
                            if c.to_string_lossy() == *ck {
                                return Some(v);
                            }
                        }
                        None
                    })
                })
            });
        if let Some(&recorded_hash) = recorded_hash {
            if let Ok(bytes) = fs::read(&path) {
                return fnv1a_hash64(&bytes) != recorded_hash;
            }
        }
        let recorded_mtime = self
            .read_mtimes
            .get(&key)
            .or_else(|| canon_key.as_ref().and_then(|k| self.read_mtimes.get(k)))
            .or_else(|| {
                canon_key.as_ref().and_then(|ck| {
                    self.read_mtimes.iter().find_map(|(k, v)| {
                        if let Ok(c) = fs::canonicalize(k) {
                            if c.to_string_lossy() == *ck {
                                return Some(v);
                            }
                        }
                        None
                    })
                })
            });
        if let Some(&recorded) = recorded_mtime {
            if let Ok(current) = fs::metadata(&path).and_then(|m| m.modified()) {
                return current > recorded;
            }
        }
        false
    }

    pub fn check_external_mtime_shift(&self, raw_path: &str) -> String {
        if self.is_external_stale_version(raw_path) {
            crate::hud::spinner_print(&format!(
                "{}⚠️  [Code-Shifting Guard]: {} was modified externally since last read!{}\n",
                YELLOW, raw_path, RESET
            ));
            return " [CODE-SHIFTING GUARD WARNING: File was modified externally since last read — verify surrounding lines]".to_string();
        }
        String::new()
    }

    pub fn pop_undo(&mut self) -> Option<String> {
        let snap = self.undo_stack.pop()?;
        match snap.previous_content {
            Some(prev) => {
                if let Err(e) = write_target_file(&snap.target, &prev) {
                    return Some(format!("Undo error ({}): {}", snap.target, e));
                }
                Some(format!(
                    "↺ Reverted: {} ({})",
                    snap.target, snap.description
                ))
            }
            None => {
                remove_target_file(&snap.target);
                Some(format!("↺ Generated file deleted: {}", snap.target))
            }
        }
    }
}

pub(crate) fn expand_tilde(path_str: &str) -> PathBuf {
    if path_str == "~" {
        return home_dir();
    }
    expand_user_path(path_str)
}

pub(crate) fn resolve_ssh_target(alias: &str) -> String {
    let cfg = load_user_config();
    for h in &cfg.hosts {
        if h.key.eq_ignore_ascii_case(alias) {
            return h.ssh_target.clone();
        }
    }
    alias.to_string()
}

/// Rejects a host alias that `ssh` would read as an option instead of a destination.
///
/// `ssh -o ConnectTimeout=8 <dest> <cmd>` parses `<dest>`, so `-oProxyCommand=<shell>` runs an
/// arbitrary *local* command before any gate can look at it — and in SOVEREIGN the gate never
/// looks. Configured aliases were already safe (`resolve_ssh_target` maps them); the raw
/// fallback returned the caller's string verbatim, which is the hole this closes.
pub(crate) fn validate_host_arg(host: &str) -> Result<(), String> {
    if host.is_empty() || host == "local" {
        return Ok(());
    }
    let looks_like_option = host.starts_with('-');
    let charset_ok = host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '@' | ':' | '[' | ']'));
    if looks_like_option || !charset_ok {
        return Err(format!(
            "BLOCKED by SPAVN Host Policy: `{}` is not a valid host alias.\n\
             A host must be a name from `hosts` in ~/.spavn/config.json (or `user@host`, `host:port`);\n\
             anything starting with `-` or containing spaces/quotes is rejected because ssh would\n\
             parse it as an option.",
            host
        ));
    }
    Ok(())
}

pub(crate) fn split_remote_prefix(raw: &str) -> Option<(String, &str)> {
    let (prefix, rest) = raw.split_once(':')?;
    if prefix.is_empty() || prefix.contains('/') || prefix.contains('\\') || prefix.len() == 1 {
        return None;
    }
    let cfg = load_user_config();
    for h in &cfg.hosts {
        if h.key != "local"
            && (h.key.eq_ignore_ascii_case(prefix) || h.ssh_target.eq_ignore_ascii_case(prefix))
        {
            return Some((h.ssh_target.clone(), rest));
        }
    }
    None
}

pub(crate) fn shell_quote_remote_path(raw: &str) -> String {
    let escape_single = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    if let Some(rest) = raw.strip_prefix("~/") {
        format!("~/{}", escape_single(rest))
    } else if raw == "~" {
        "~".to_string()
    } else {
        escape_single(raw)
    }
}

pub(crate) fn read_target_file(raw_path: &str) -> Result<String, String> {
    if let Some((ssh_host, remote_path)) = split_remote_prefix(raw_path) {
        let quoted = shell_quote_remote_path(remote_path);
        let out = Command::new("ssh")
            .args([
                "-o",
                "ConnectTimeout=5",
                &ssh_host,
                &format!("cat -- {}", quoted),
            ])
            .output()
            .map_err(|e| format!("SSH error: {}", e))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).to_string())
        } else {
            Err(format!(
                "Remote read error ({}): {}",
                ssh_host,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    } else {
        let path = expand_tilde(raw_path);
        fs::read_to_string(&path).map_err(|e| {
            let hint = suggest_similar_path(raw_path);
            format!("Read error ({}): {}{}", path.display(), e, hint)
        })
    }
}

pub(crate) fn suggest_similar_path(raw_path: &str) -> String {
    let target_name = Path::new(raw_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if target_name.is_empty() {
        return String::new();
    }
    let cwd = crate::memory::current_workdir();
    fn walk_find(dir: &Path, target: &str, depth: usize) -> Option<PathBuf> {
        if depth > 3 {
            return None;
        }
        let rd = fs::read_dir(dir).ok()?;
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') || name_str == "target" || name_str == "node_modules" {
                continue;
            }
            if p.is_file() && name_str.eq_ignore_ascii_case(target) {
                return Some(p);
            } else if p.is_dir() {
                if let Some(found) = walk_find(&p, target, depth + 1) {
                    return Some(found);
                }
            }
        }
        None
    }
    if let Some(found) = walk_find(Path::new(&cwd), target_name, 0) {
        let rel = found.strip_prefix(Path::new(&cwd)).unwrap_or(&found);
        return format!(" -> Did you mean '{}'?", rel.display());
    }
    String::new()
}
pub(crate) fn write_target_file(raw_path: &str, content: &str) -> Result<(), String> {
    if let Some((ssh_host, remote_path)) = split_remote_prefix(raw_path) {
        let quoted = shell_quote_remote_path(remote_path);
        let mut child = Command::new("ssh")
            .args([
                "-o",
                "ConnectTimeout=5",
                &ssh_host,
                &format!("mkdir -p \"$(dirname -- {})\" && cat > {}", quoted, quoted),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("SSH write error: {}", e))?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(e) = stdin.write_all(content.as_bytes()) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Remote write error: {}", e));
            }
        }
        match child.wait_with_output() {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => Err(format!(
                "Remote write failed with status {}: {}",
                o.status,
                String::from_utf8_lossy(&o.stderr).trim()
            )),
            Err(e) => Err(format!("Remote write error: {}", e)),
        }
    } else {
        let path = expand_tilde(raw_path);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        write_atomic(&path, content).map_err(|e| format!("Write error ({}): {}", path.display(), e))
    }
}

pub(crate) static ATOMIC_WRITE_SEQ: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Temp file in the same dir + rename: a crash or full disk never leaves a truncated target.
/// Follows symlinks (including broken symlinks) and keeps the existing file's permissions.
pub(crate) fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| {
        if let Ok(link_dest) = fs::read_link(path) {
            if link_dest.is_absolute() {
                link_dest
            } else {
                path.parent().unwrap_or(Path::new(".")).join(link_dest)
            }
        } else {
            path.to_path_buf()
        }
    });
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = target.with_file_name(format!(
        ".{}.spavn-tmp-{}-{}",
        name,
        std::process::id(),
        seq
    ));
    let result = (|| {
        fs::write(&tmp, content)?;
        if let Ok(meta) = fs::metadata(&target) {
            fs::set_permissions(&tmp, meta.permissions())?;
        }
        fs::rename(&tmp, &target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub(crate) fn remove_target_file(raw_path: &str) {
    if let Some((ssh_host, remote_path)) = split_remote_prefix(raw_path) {
        let quoted = shell_quote_remote_path(remote_path);
        let _ = Command::new("ssh")
            .args([
                "-o",
                "ConnectTimeout=5",
                &ssh_host,
                &format!("rm -f -- {}", quoted),
            ])
            .output();
    } else {
        let path = expand_tilde(raw_path);
        let _ = fs::remove_file(path);
    }
}

#[cfg(unix)]
extern "C" {
    pub(crate) fn kill(pid: i32, sig: i32) -> i32;
    pub(crate) fn setsid() -> i32;
    pub(crate) fn getpgrp() -> i32;
    pub(crate) fn tcgetpgrp(fd: i32) -> i32;
    pub(crate) fn tcsetpgrp(fd: i32, pgrp: i32) -> i32;
    fn getdtablesize() -> i32;
    // Variadic in C: declaring the third argument as fixed breaks the arm64 macOS calling convention.
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

/// Keeps a long-lived child from holding other commands' pipes open. macOS has no atomic
/// `pipe2(O_CLOEXEC)`, so a child forked while another thread is creating a pipe inherits its write
/// end, and that thread's `.output()` then waits for EOF until this child exits.
pub(crate) fn drop_inherited_fds(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        const F_SETFD: i32 = 2;
        const FD_CLOEXEC: i32 = 1;
        // SAFETY: `fcntl` is async-signal-safe, and marking a descriptor close-on-exec leaves std's
        // own exec-error pipe working until the exec itself.
        unsafe {
            let limit = getdtablesize().clamp(256, 4096);
            cmd.pre_exec(move || {
                for fd in 3..limit {
                    let _ = fcntl(fd, F_SETFD, FD_CLOEXEC);
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

#[cfg(unix)]
pub(crate) unsafe fn setsid_and_cloexec() {
    let _ = setsid();
}

#[cfg(unix)]
pub fn reclaim_foreground_tty() {
    unsafe {
        let my_pgrp = getpgrp();
        if my_pgrp > 0 {
            let cur = tcgetpgrp(0);
            if cur > 0 && cur != my_pgrp {
                let _ = tcsetpgrp(0, my_pgrp);
            }
        }
    }
}

pub(crate) const MAX_CAPTURE_BYTES: u64 = 4 * 1024 * 1024;

/// How long to wait for a pipe to close once the command itself is gone.
pub(crate) const PIPE_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Output collected by a reader thread, readable before the pipe reaches EOF.
pub(crate) struct Capture {
    buf: Arc<std::sync::Mutex<Vec<u8>>>,
    done: std::sync::mpsc::Receiver<()>,
}

impl Capture {
    /// Returns what was captured once the pipe closes, or at `deadline`. A command can leave a
    /// background process holding the pipe (`my-daemon &` in a hook), so EOF may never come.
    fn finish(self, deadline: std::time::Instant) -> Vec<u8> {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let _ = self.done.recv_timeout(left);
        std::mem::take(&mut *self.buf.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Keeps the first MAX_CAPTURE_BYTES, then drains the pipe so the child never blocks.
pub(crate) fn capture_capped<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> Capture {
    let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (tx, done) = std::sync::mpsc::channel();
    let shared = buf.clone();
    std::thread::spawn(move || {
        let _tx = tx; // dropped at EOF, which wakes `finish`
        let Some(mut pipe) = pipe else { return };
        let mut chunk = [0u8; 16 * 1024];
        let mut kept = 0usize;
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let take = n.min((MAX_CAPTURE_BYTES as usize).saturating_sub(kept));
                    kept += take;
                    if take > 0 {
                        let mut buf = shared.lock().unwrap_or_else(|e| e.into_inner());
                        buf.extend_from_slice(&chunk[..take]);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    Capture { buf, done }
}

/// SIGKILL the whole process group so grandchildren release the pipes.
pub(crate) fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        kill(-(child.id() as i32), 9);
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .output();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Turns a spawn failure into something the model can act on.
///
/// `search` and `glob` shell out to `rg`; when it is missing, `io::Error` says only "No such file
/// or directory", which reads like a path bug and sends the model hunting for the wrong thing.
pub(crate) fn spawn_error_message(cmd: &Command, err: &std::io::Error) -> String {
    if err.kind() == std::io::ErrorKind::NotFound {
        let program = cmd.get_program().to_string_lossy().to_string();
        return format!(
            "`{}` is not installed or not on PATH; install it, or use `read`/`bash` instead",
            program
        );
    }
    err.to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolTimeoutPolicy {
    pub default_sec: u64,
    pub min_sec: u64,
    pub max_sec: u64,
}

/// Centralized OMP-style tool timeout registry (`packages/coding-agent/src/tools/tool-timeouts.ts`).
pub fn tool_timeout_policy(tool: &str) -> ToolTimeoutPolicy {
    match tool {
        "bash" => ToolTimeoutPolicy {
            default_sec: 300,
            min_sec: 1,
            max_sec: 3600,
        },
        "web" => ToolTimeoutPolicy {
            default_sec: 30,
            min_sec: 1,
            max_sec: 300,
        },
        "lsp" => ToolTimeoutPolicy {
            default_sec: 60,
            min_sec: 5,
            max_sec: 600,
        },
        "wait" => ToolTimeoutPolicy {
            default_sec: 300,
            min_sec: 1,
            max_sec: 3600,
        },
        "search" | "glob" => ToolTimeoutPolicy {
            default_sec: 15,
            min_sec: 1,
            max_sec: 60,
        },
        _ => ToolTimeoutPolicy {
            default_sec: 60,
            min_sec: 1,
            max_sec: 600,
        },
    }
}

/// Clamps `requested_sec` against `tool_timeout_policy(tool)` and optional `max_ceiling_sec`
/// (`toolsMaxTimeoutSec` in `~/.spavn/config.json`).
/// Passing `Some(0)` disables the hard kill timeout (`None`), matching OMP (`timeout: 0`).
pub fn clamp_tool_timeout(
    tool: &str,
    requested_sec: Option<u64>,
    max_ceiling_sec: Option<u64>,
) -> (Option<u64>, Option<String>) {
    if requested_sec == Some(0) {
        return (None, None);
    }
    let policy = tool_timeout_policy(tool);
    let effective_max = match max_ceiling_sec.filter(|&c| c > 0) {
        Some(c) => policy.max_sec.min(c).max(policy.min_sec),
        None => policy.max_sec,
    };
    let raw = requested_sec.unwrap_or(policy.default_sec);
    let clamped = raw.clamp(policy.min_sec, effective_max);
    let notice = if requested_sec.is_some() && clamped != raw {
        let ceiling_note = max_ceiling_sec
            .filter(|&c| c > 0 && c < policy.max_sec)
            .map(|c| format!("; global toolsMaxTimeoutSec ceiling {}s", c))
            .unwrap_or_default();
        Some(format!(
            "Timeout clamped to {}s (requested {}s; allowed range {}–{}s{})",
            clamped, raw, policy.min_sec, effective_max, ceiling_note
        ))
    } else {
        None
    };
    (Some(clamped), notice)
}

/// OMP `computeAutoBackgroundMs(thresholdMs, hardTimeoutMs)`:
/// keeps the foreground wait threshold at least 1s below the hard kill timeout.
pub fn compute_auto_background_ms(threshold_ms: u64, hard_timeout_ms: Option<u64>) -> u64 {
    if threshold_ms == 0 {
        return 0;
    }
    match hard_timeout_ms {
        None => threshold_ms,
        Some(t) => threshold_ms.min(t.saturating_sub(1000)),
    }
}

pub(crate) fn run_command_with_timeout(
    cmd: Command,
    timeout_sec: u64,
) -> Result<(i32, Vec<u8>, Vec<u8>, bool), String> {
    run_command_with_timeout_and_stdin(cmd, timeout_sec, None)
}

/// Gives a child its own hidden console on Windows, the counterpart of `setsid` on Unix: sharing
/// ours lets it write straight to the screen or change the console mode under the TUI even when
/// its stdio is piped.
pub(crate) fn detach_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

pub(crate) fn run_command_with_timeout_and_stdin(
    mut cmd: Command,
    timeout_sec: u64,
    stdin_bytes: Option<&[u8]>,
) -> Result<(i32, Vec<u8>, Vec<u8>, bool), String> {
    if stdin_bytes.is_some() {
        cmd.stdin(std::process::Stdio::piped());
    } else {
        cmd.stdin(std::process::Stdio::null());
    }
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                setsid_and_cloexec();
                Ok(())
            });
        }
    }
    detach_console(&mut cmd);
    drop_inherited_fds(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| spawn_error_message(&cmd, &e))?;
    if let Some(input) = stdin_bytes {
        if let Some(mut child_stdin) = child.stdin.take() {
            let payload = input.to_vec();
            std::thread::spawn(move || {
                let _ = child_stdin.write_all(&payload);
                let _ = child_stdin.flush();
            });
        }
    }
    let out_handle = capture_capped(child.stdout.take());
    let err_handle = capture_capped(child.stderr.take());

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_sec.max(1));
    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    break status
                        .code()
                        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
                }
                #[cfg(not(unix))]
                {
                    break status.code().unwrap_or(-1);
                }
            }
            Ok(None) => {
                if crate::is_interrupted() {
                    kill_group(&mut child);
                    let deadline = std::time::Instant::now() + PIPE_GRACE;
                    let out_bytes = out_handle.finish(deadline);
                    let mut err_bytes = err_handle.finish(deadline);
                    err_bytes
                        .extend_from_slice(b"\n[SPAVN Interrupt: Komut Esc/Ctrl+C ile durduruldu]");
                    return Ok((-2, out_bytes, err_bytes, false));
                }
                if std::time::Instant::now() >= deadline {
                    kill_group(&mut child);
                    timed_out = true;
                    break -1;
                }
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    #[cfg(unix)]
    reclaim_foreground_tty();

    let deadline = std::time::Instant::now() + PIPE_GRACE;
    let out_bytes = out_handle.finish(deadline);
    let err_bytes = err_handle.finish(deadline);
    Ok((exit_code, out_bytes, err_bytes, timed_out))
}

/// Strips everything a terminal would interpret, keeping tabs.
///
/// `detail` and `action_title` carry model-controlled bytes (file content, shell command, MCP
/// arguments). A leading `\x1b[1A\x1b[2K` reached the prompt verbatim and let a caller erase the
/// path line it was asking the user to approve, then print a benign one in its place.
pub(crate) fn gate_safe(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect()
}

pub(crate) fn prompt_user_approval(
    ctx: &mut ToolContext,
    action_title: &str,
    detail: &str,
) -> bool {
    if !ctx.can_prompt {
        return false;
    }
    match ctx.approver.ask(action_title, detail, ctx.access) {
        ApprovalAnswer::Approve => true,
        ApprovalAnswer::Deny => false,
        // Widening the mode is the caller's job: an approver never mutates agent state.
        ApprovalAnswer::Sovereign => {
            ctx.access = AccessMode::Sovereign;
            ctx.approver.notice(crate::config::tr_en(
                "Erişim modu SOVEREIGN (Tam Otonom) olarak güncellendi.",
                "Access mode switched to SOVEREIGN (Full Autonomous).",
            ));
            true
        }
    }
}

pub fn execute_tool(ctx: &mut ToolContext, name: &str, args_json: &str) -> String {
    execute_tool_pipeline(ctx, name, args_json).text
}

/// Typed tool pipeline: policy checks (phase lock, argument parse, pre-hooks),
/// dispatch, post-hooks and context injection, returning a `ToolOutcome`.
pub(crate) fn execute_tool_pipeline(
    ctx: &mut ToolContext,
    name: &str,
    args_json: &str,
) -> crate::tools::registry::ToolOutcome {
    use crate::tools::registry::{ToolOutcome, ToolSource};
    ctx.tool_step_counter += 1;
    let normalized = name.trim().to_lowercase();
    let mut source = if normalized.starts_with("mcp__") {
        ToolSource::Mcp
    } else {
        ToolSource::Builtin
    };
    if ctx.phase == crate::spavn_engine::AgentPhase::Plan && phase_locked_tool(&normalized) {
        return ToolOutcome::blocked(
            format!(
                "[SPAVN] READ-ONLY PHASE (PLAN): tool '{}' is locked. Present your plan and stop; the user unlocks changes with /code or \\\\ . Do not retry write, edit or bash.",
                normalized
            ),
            source,
        );
    }
    let mut args = match parse_args_resilient(args_json) {
        Ok(args) => args,
        Err(defect) => {
            return ToolOutcome::blocked(malformed_args_error(&normalized, &defect), source)
        }
    };
    let hook_cwd = ctx.effective_workspace_cwd();
    let pre_contexts = match crate::hooks::run_pre_tool(&hook_cwd, &normalized, &mut args) {
        Ok(contexts) => contexts,
        Err(blocked) => return ToolOutcome::blocked(blocked, source),
    };
    let secrets_active = crate::secrets::has_secrets();
    if secrets_active {
        let _ = crate::secrets::substitute_json_value(&mut args);
    }
    let mut tool_output = match normalized.as_str() {
        "read" | "read_file" | "cat" | "view" | "notebookread" => exec_read(ctx, &args),
        "edit" | "edit_file" | "replace" | "patch" | "multiedit" | "notebookedit" => {
            exec_edit_guarded(ctx, &args)
        }
        "write" | "write_file" | "create_file" | "save" => exec_write_guarded(ctx, &args),
        "bash" | "run_command" | "shell" | "exec" | "terminal" => exec_bash(ctx, &args),
        "search" | "grep" | "rg" | "find_in_files" => exec_search(ctx, &args),
        "glob" | "find_files" | "list_files" | "file_glob" => exec_glob(ctx, &args),
        "memory" | "recall_memory" | "remember" => exec_memory(ctx, &args),
        "skill" | "load_skill" | "use_skill" => exec_skill(&args),
        "web" | "web_search" | "websearch" | "webfetch" | "web_fetch" => exec_web(ctx, &args),
        "subagent" | "spawn_submodels" | "task" | "delegate" | "agent" => exec_subagent(ctx, &args),
        "lsp" | "mcp" | "goto_definition" | "find_references" | "document_symbols" => {
            exec_lsp_and_mcp(ctx, &args)
        }
        "ast_grep" | "ast_edit" | "sg" => exec_ast_grep(ctx, &args),
        "context_notes" => exec_context_notes(ctx, &args),
        "new_context" => exec_new_context(ctx, &args),
        "wait" => exec_wait(ctx, &args),
        "manage_skill" => exec_manage_skill(ctx, &args),
        "retain" => exec_retain(ctx, &args),
        "recall" => exec_recall(ctx, &args),
        "reflect" => exec_reflect(ctx, &args),
        "memory_edit" => exec_memory_edit(ctx, &args),
        "learn" => exec_learn(ctx, &args),
        "think" => exec_think(ctx, &args),
        "goal" => exec_goal(ctx, &args),
        "github" => exec_github(ctx, &args),
        "gitlab" => exec_gitlab(ctx, &args),
        "security_scan" => exec_security_scan(ctx, &args),
        "video_read" => exec_video_read(ctx, &args),
        "debug" | "dap" => exec_dap(ctx, &args),
        "eval" | "repl" | "python" | "notebook" => exec_eval(ctx, &args),
        "browser" | "browse" | "screenshot" => exec_browser(ctx, &args),
        "computer" | "desktop" => exec_computer(ctx, &args),
        "checkpoint" => exec_checkpoint(ctx, &args),
        "rewind" => exec_rewind(ctx, &args),
        "commit" | "selective_commit" => exec_selective_commit_tool(ctx, &args),
        "tts" | "speak" => exec_tts(ctx, &args),
        "generate_image" | "image_gen" | "image" => exec_generate_image(ctx, &args),
        "archive" | "history" | "session_history" => exec_archive(&args),
        "todo" | "todos" | "todowrite" | "todoread" => exec_todo(ctx, &args),
        "find" | "find_code" | "locate" => exec_find(ctx, &args),
        other if other.starts_with("mcp__") => exec_mcp_direct(ctx, other, &args),
        "ask" | "ask_user" | "clarify" => exec_ask(ctx, &args),
        _ => {
            if let Some(ext_out) = crate::hooks::run_extension_tool(&hook_cwd, &normalized, &args) {
                source = ToolSource::Extension;
                ext_out
            } else {
                return ToolOutcome::blocked(
                    format!(
                        "Unknown tool '{}'. Valid tools are: read, edit, write, bash, search, find, glob, memory, archive, skill, web, subagent, lsp, debug, ast_grep, eval, browser, ask.",
                        name
                    ),
                    source,
                );
            }
        }
    };
    if secrets_active {
        tool_output = crate::secrets::redact_text(&tool_output);
    }
    tool_output = crate::hooks::run_post_tool(&hook_cwd, &normalized, &args, &tool_output);
    if !pre_contexts.is_empty() {
        tool_output.push_str("\n\n");
        tool_output.push_str(&pre_contexts.join("\n\n"));
    }
    if secrets_active {
        tool_output = crate::secrets::redact_text(&tool_output);
    }
    ToolOutcome::ok(tool_output).with_source(source)
}

fn rule_target_path(raw: &str) -> &str {
    if let Some((head, tail)) = raw.rsplit_once(':') {
        if !tail.is_empty()
            && tail
                .chars()
                .all(|c| c.is_ascii_digit() || c == '-' || c == ',' || c == ' ')
        {
            return head;
        }
    }
    raw
}

fn append_rule_warnings(out: &mut String, warnings: &[String]) {
    if warnings.is_empty() {
        return;
    }
    out.push_str("\n\n");
    out.push_str(&warnings.join("\n\n"));
}

/// Runs `.spavn/rules` trigger rules around an edit. Block rules reject before touching the
/// file; remind rules are appended to the successful tool result so the model sees them
/// immediately in the same turn.
fn exec_edit_guarded(ctx: &mut ToolContext, args: &Value) -> String {
    let raw_path = get_str_alias(args, &["path", "file_path", "file", "filepath"]);
    let path = rule_target_path(raw_path);
    let new_text = get_str_alias(
        args,
        &[
            "new_text",
            "new_string",
            "new_str",
            "replace",
            "replacement",
        ],
    );
    let cwd = ctx.effective_workspace_cwd();
    if let Err(block) = crate::harness::path_guard::guard_write_target(&cwd, raw_path) {
        return block;
    }
    let mut warnings: Vec<String> = Vec::new();
    match crate::rules::check_edit_content(&cwd, "edit", path, new_text) {
        Err(block) => return block,
        Ok(w) => warnings.extend(w),
    }
    let mut out = exec_edit(ctx, args);
    if out.starts_with("Successfully") {
        if new_text.trim().is_empty() {
            warnings.clear();
        }
        let extra = crate::rules::post_edit_reminders(&cwd, "edit", path, &warnings);
        warnings.extend(extra);
        append_rule_warnings(&mut out, &warnings);
    }
    out
}

fn exec_write_guarded(ctx: &mut ToolContext, args: &Value) -> String {
    let raw_path = get_str_alias(args, &["path", "file_path", "file", "filepath"]);
    let content = get_str_alias(args, &["content", "text", "body", "code"]);
    if crate::internal_urls::is_internal_url(raw_path) {
        return match crate::internal_urls::write_internal_url(raw_path, content) {
            Ok(msg) => msg,
            Err(e) => format!("write error: {e}"),
        };
    }
    let path = rule_target_path(raw_path);
    let cwd = ctx.effective_workspace_cwd();
    if let Err(block) = crate::harness::path_guard::guard_write_target(&cwd, raw_path) {
        return block;
    }
    let mut warnings: Vec<String> = Vec::new();
    match crate::rules::check_edit_content(&cwd, "write", path, content) {
        Err(block) => return block,
        Ok(w) => warnings.extend(w),
    }
    let mut out = exec_write(ctx, args);
    if out.starts_with("Successfully") {
        let extra = crate::rules::post_edit_reminders(&cwd, "write", path, &warnings);
        warnings.extend(extra);
        append_rule_warnings(&mut out, &warnings);
    }
    out
}

/// Selective commit tool: commits only agent-touched paths (or an explicit subset) using an
/// isolated temporary `GIT_INDEX_FILE`, leaving other staged/unstaged work untouched.
fn exec_selective_commit_tool(ctx: &mut ToolContext, args: &Value) -> String {
    let op = get_str_alias(args, &["op", "action"]).trim().to_lowercase();
    let op = if op.is_empty() { "commit" } else { op.as_str() };
    let cwd = ctx.effective_workspace_cwd();
    let touched: Vec<String> = ctx.undo_stack.iter().map(|s| s.target.clone()).collect();
    let explicit: Option<Vec<String>> = args
        .get("paths")
        .or_else(|| args.get("files"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());

    match op {
        "draft" | "preview" | "status" => {
            match crate::harness::selective_commit::draft_selective_commit(
                &cwd,
                &touched,
                explicit.as_deref(),
            ) {
                Ok(d) => {
                    let mut out = format!(
                        "Selective commit draft ({}):\n  selected ({}): {}\n",
                        d.repo_root.display(),
                        d.selected_paths.len(),
                        d.selected_paths.join(", ")
                    );
                    if !d.untouched_dirty_paths.is_empty() {
                        out.push_str(&format!(
                            "  untouched dirty ({}): {}\n",
                            d.untouched_dirty_paths.len(),
                            d.untouched_dirty_paths.join(", ")
                        ));
                    }
                    if !d.diff_stat.trim().is_empty() {
                        out.push_str("\nDiff stat:\n");
                        out.push_str(&d.diff_stat);
                    }
                    out
                }
                Err(e) => format!("commit draft error: {e}"),
            }
        }
        "commit" | "create" => {
            let subject = get_str_alias(args, &["subject", "message", "title"]).trim();
            if subject.is_empty() {
                return "commit error: missing required `subject`.".to_string();
            }
            let body = get_str_alias(args, &["body", "details"]).trim();
            let body_opt = if body.is_empty() { None } else { Some(body) };
            if ctx.access == AccessMode::Safe
                && !prompt_user_approval(
                    ctx,
                    &format!("Selective git commit: {subject}"),
                    &format!(
                        "paths: {}",
                        explicit.as_deref().unwrap_or(&touched).join(", ")
                    ),
                )
            {
                return "User rejected selective commit in SAFE mode.".to_string();
            }
            match crate::harness::selective_commit::execute_selective_commit(
                &cwd,
                &touched,
                explicit.as_deref(),
                subject,
                body_opt,
            ) {
                Ok(r) => {
                    let short = &r.commit_sha[..r.commit_sha.len().min(10)];
                    let mut out = format!(
                        "Committed {} ({}) — {} file(s): {}",
                        short,
                        r.subject,
                        r.committed_paths.len(),
                        r.committed_paths.join(", ")
                    );
                    if !r.untouched_dirty_paths.is_empty() {
                        out.push_str(&format!(
                            "\nUntouched dirty files preserved: {}",
                            r.untouched_dirty_paths.join(", ")
                        ));
                    }
                    out
                }
                Err(e) => format!("commit error: {e}"),
            }
        }
        other => format!("commit error: unknown op `{other}` (expected `draft` or `commit`)."),
    }
}

/// Asks the human a clarifying question. Without someone to answer (sub-agent, headless run,
/// desktop bridge, no TTY) it returns the stated default immediately instead of blocking.
pub(crate) fn exec_ask(ctx: &ToolContext, args: &Value) -> String {
    let question = get_str_alias(args, &["question", "prompt", "message"]).trim();
    if question.is_empty() {
        return "ask error: missing required 'question' parameter.".to_string();
    }
    let options: Vec<String> = args
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let default_val = get_str_alias(args, &["default", "recommended"]).trim();
    let fallback = if !default_val.is_empty() {
        default_val.to_string()
    } else if let Some(first) = options.first() {
        first.clone()
    } else {
        "proceed with the safest conservative default".to_string()
    };

    if !ctx.can_prompt || crate::events::is_installed() || !crate::hud::stdin_is_tty() {
        return format!(
            "[SPAVN ask — no interactive user; using default]: {}",
            fallback
        );
    }

    crate::hud::pause_active_spinner();
    let mut prompt = format!("\n{}❓ {}{}\n", CYAN, gate_safe(question), RESET);
    for (idx, opt) in options.iter().enumerate() {
        let mark = if *opt == fallback { " (default)" } else { "" };
        prompt.push_str(&format!("  {}. {}{}\n", idx + 1, gate_safe(opt), mark));
    }
    prompt.push_str(&format!(
        "{}→ Answer [Enter = {}]: {}",
        YELLOW,
        gate_safe(&fallback),
        RESET
    ));
    let answer = crate::hud::read_question_line(&prompt);
    crate::hud::resume_active_spinner();
    let Some(line) = answer else {
        return "[SPAVN ask — the user cancelled without answering; do not assume the default]"
            .to_string();
    };
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return format!("User accepted default: {}", fallback);
    }
    match trimmed.parse::<usize>() {
        Ok(n) if (1..=options.len()).contains(&n) => {
            format!("User selected option {}: {}", n, options[n - 1])
        }
        _ => format!("User answered: {}", trimmed),
    }
}

/// Tools that neither mutate the workspace nor reach for shared process state.
///
/// Deliberately excluded: `edit`/`write` (they push onto `undo_stack`, which must stay in
/// declared order for `/undo`), `bash` (may hold `target/` locks or prompt), `subagent`
/// (spawns its own threads) and `mcp` (an unknown server may have side effects).
pub fn parallel_safe_tool(name: &str) -> bool {
    matches!(
        name.trim().to_lowercase().as_str(),
        "read"
            | "read_file"
            | "cat"
            | "view"
            | "notebookread"
            | "search"
            | "grep"
            | "rg"
            | "find_in_files"
            | "glob"
            | "find_files"
            | "list_files"
            | "file_glob"
            | "skill"
            | "load_skill"
            | "use_skill"
            | "web"
            | "web_search"
            | "websearch"
            | "webfetch"
            | "web_fetch"
            | "archive"
            | "history"
            | "session_history"
            | "find"
            | "find_code"
            | "locate"
            | "recall"
            | "reflect"
            | "think"
    )
}

/// Checks whether a single read-only tool call is guaranteed not to trigger an interactive
/// approval prompt, so it can safely join a parallel batch without contending on stdin.
///
/// - `Safe` mode may prompt on any call -> never batched.
/// - `Auto` mode never prompts on `web`/`skill`, and only prompts on `read`/`search`/`glob`
///   when `PathPolicy::check(_, false)` returns `PathRisk::Ask` (outside workspace or secrets).
/// - `Sovereign` mode waives ordinary `PathRisk::Ask`, but `even_sovereign` secret paths
///   still prompt and therefore stay serial.
pub fn batch_call_safe(ctx: &ToolContext, name: &str, args_json: &str) -> bool {
    if ctx.access == AccessMode::Safe || !parallel_safe_tool(name) {
        return false;
    }
    let norm = name.trim().to_lowercase();
    if matches!(
        norm.as_str(),
        "skill"
            | "load_skill"
            | "use_skill"
            | "web"
            | "web_search"
            | "websearch"
            | "webfetch"
            | "web_fetch"
            | "archive"
            | "history"
            | "session_history"
    ) {
        return true;
    }
    // Unparseable arguments are rejected by `execute_tool` before any prompt.
    let Ok(args) = parse_args_resilient(args_json) else {
        return true;
    };
    let raw_path = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .or_else(|| args.get("file"))
        .or_else(|| args.get("dir"))
        .or_else(|| args.get("root"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let default_target = if matches!(
        norm.as_str(),
        "read" | "read_file" | "cat" | "view" | "notebookread"
    ) {
        match raw_path {
            Some(p) => p,
            None => return true, // missing-path error returns immediately without prompting
        }
    } else {
        raw_path.unwrap_or(".")
    };

    let mut policy = ctx.policy.clone();
    policy.cwd = ctx.effective_workspace_cwd();

    // `search` supports `;`-separated paths; every segment must be prompt-free.
    for seg in default_target.split(';') {
        let seg = seg.trim();
        if seg.is_empty() || split_remote_prefix(seg).is_some() {
            continue;
        }
        let no_query = seg.split('?').next().unwrap_or(seg);
        let clean = match no_query.rsplit_once(':') {
            Some((base, tail))
                if !base.is_empty()
                    && tail
                        .chars()
                        .next()
                        .map(|c| c.is_ascii_digit() || c == '-')
                        .unwrap_or(false) =>
            {
                base.trim()
            }
            _ => no_query,
        };
        match policy.check(clean, false) {
            PathRisk::Allow | PathRisk::Deny { .. } => {}
            PathRisk::Ask { even_sovereign, .. } => {
                if even_sovereign || ctx.access != AccessMode::Sovereign {
                    return false;
                }
            }
        }
    }
    true
}

/// Runs a run of independent read-only calls concurrently and returns their results in the
/// order they were declared.
///
/// Each worker gets its own `ToolContext`, so `read_mtimes`, `read_ranges` and
/// `tool_step_counter` are never shared across threads. Every worker is stamped with a distinct
/// step number in declared order, which is what keeps the code-shifting guard meaningful; the
/// per-file bookkeeping is then merged back into `ctx` sequentially so the serial path sees the
/// same state it would have after calling each tool in turn.
pub fn execute_read_only_batch(ctx: &mut ToolContext, calls: &[(String, String)]) -> Vec<String> {
    if calls.len() <= 1 {
        return Vec::new();
    }
    // Two workers could both reach `prompt_user_approval`, and two prompts read the same stdin.
    // Refuse the batch if any call might prompt under the active access mode and path policy.
    if calls
        .iter()
        .any(|(name, args)| !batch_call_safe(ctx, name, args))
    {
        return Vec::new();
    }
    let base = ctx.tool_step_counter;
    let mut locals: Vec<ToolContext> = calls
        .iter()
        .enumerate()
        .map(|(idx, _)| {
            let mut local = ctx.clone();
            // A batch is one step of the loop, not one step per call, so hand each worker a
            // stable, distinct stamp instead of letting them all share `base + 1`.
            local.tool_step_counter = base + idx + 1;
            local
        })
        .collect();

    let results: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = locals
            .iter_mut()
            .zip(calls.iter())
            .map(|(local, (name, args))| s.spawn(move || execute_tool(local, name, args)))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| "Tool error: worker thread panicked.".to_string())
            })
            .collect()
    });

    for local in locals {
        ctx.read_mtimes.extend(local.read_mtimes);
        ctx.read_hashes.extend(local.read_hashes);
        ctx.read_ranges.extend(local.read_ranges);
    }
    ctx.tool_step_counter = base + calls.len();
    results
}

pub fn phase_locked_tool(name: &str) -> bool {
    matches!(
        name,
        "write"
            | "write_file"
            | "create_file"
            | "save"
            | "edit"
            | "edit_file"
            | "replace"
            | "patch"
            | "multiedit"
            | "notebookedit"
            | "bash"
            | "run_command"
            | "shell"
            | "exec"
            | "terminal"
            | "eval"
            | "repl"
            | "python"
            | "notebook"
            | "computer"
            | "desktop"
            | "checkpoint"
            | "rewind"
            | "commit"
            | "selective_commit"
            | "tts"
            | "speak"
            | "generate_image"
            | "image_gen"
            | "image"
            | "manage_skill"
            | "retain"
            | "learn"
            | "memory_edit"
    )
}

/// Cleanly shuts down persistent background tool helpers (headless browser, eval kernels)
/// before the CLI exits so no orphan child processes or temp profile dirs remain.
pub fn shutdown_persistent_tools() {
    browser::shutdown_browser();
    eval::shutdown_kernels();
}

#[cfg(all(test, unix))]
mod inherited_fd_tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn a_long_lived_child_does_not_inherit_open_descriptors() {
        const F_DUPFD: i32 = 0;
        let file = fs::File::open("/dev/null").unwrap();
        // A plain dup has no close-on-exec flag, like a pipe caught mid-creation on macOS.
        let leaked = unsafe { fcntl(file.as_raw_fd(), F_DUPFD, 100) };
        assert!(leaked >= 100);
        let sees_fd = |guarded: bool| {
            let mut cmd = Command::new("bash");
            cmd.args(["-c", &format!("true <&{leaked}")])
                .stderr(std::process::Stdio::null());
            if guarded {
                drop_inherited_fds(&mut cmd);
            }
            cmd.status().unwrap().success()
        };
        assert!(sees_fd(false), "the unguarded child must inherit it");
        assert!(!sees_fd(true));
        unsafe {
            const F_SETFD: i32 = 2;
            let _ = fcntl(leaked, F_SETFD, 1);
        }
    }
}

#[cfg(all(test, unix))]
mod capture_tests {
    use super::*;

    fn run(script: &str, timeout: u64) -> (i32, String, bool, std::time::Duration) {
        let mut cmd = Command::new("bash");
        cmd.args(["-c", script]);
        let started = std::time::Instant::now();
        let (code, out, _, timed_out) = run_command_with_timeout(cmd, timeout).unwrap();
        let out = String::from_utf8_lossy(&out).into_owned();
        (code, out, timed_out, started.elapsed())
    }

    #[test]
    fn a_background_process_holding_the_pipe_does_not_hang_the_command() {
        let (code, out, timed_out, took) = run("sleep 20 & echo ready", 15);
        assert_eq!((code, out.as_str(), timed_out), (0, "ready\n", false));
        assert!(took < std::time::Duration::from_secs(10), "{took:?}");
    }

    #[test]
    fn output_is_complete_up_to_the_cap() {
        let (code, out, _, _) = run("head -c 1000000 /dev/zero | tr '\\0' x", 30);
        assert_eq!((code, out.len()), (0, 1_000_000));
        let (code, out, _, _) = run("head -c 6000000 /dev/zero | tr '\\0' x", 30);
        assert_eq!((code, out.len()), (0, MAX_CAPTURE_BYTES as usize));
    }
}
