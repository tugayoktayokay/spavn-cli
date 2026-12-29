use super::*;

use std::io::Read;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

type TapHandles = (
    Arc<Mutex<LiveStreamTap>>,
    Option<std::thread::JoinHandle<()>>,
    Option<std::thread::JoinHandle<()>>,
);

#[derive(Clone, Debug)]
pub struct BgJobEntry {
    pub id: String,
    pub pid: u32,
    pub command: String,
    pub log_path: PathBuf,
    pub started_at: std::time::Instant,
    pub exit_code: Option<i32>,
}

#[derive(Clone, Debug)]
pub struct BgJobCompletionNotice {
    pub job_id: String,
    pub pid: u32,
    pub command: String,
    pub exit_code: i32,
    pub timed_out: bool,
    pub elapsed_sec: u64,
    pub log_path: PathBuf,
    pub tail_preview: String,
}

static BG_JOBS: LazyLock<Mutex<Vec<BgJobEntry>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static BG_NOTIFICATIONS: LazyLock<Mutex<Vec<BgJobCompletionNotice>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
static BG_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

fn bg_jobs_registry() -> &'static Mutex<Vec<BgJobEntry>> {
    &BG_JOBS
}

pub fn list_bg_jobs() -> Vec<BgJobEntry> {
    BG_JOBS.lock().map(|g| g.clone()).unwrap_or_default()
}

pub fn pop_completed_bg_notifications() -> Vec<BgJobCompletionNotice> {
    BG_NOTIFICATIONS
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default()
}

fn consume_bg_notification(job_id: &str) {
    if let Ok(mut q) = BG_NOTIFICATIONS.lock() {
        q.retain(|n| n.job_id != job_id);
    }
}

pub fn handle_bg_job_slash(arg: &str) -> String {
    let trimmed = arg.trim();
    if trimmed.is_empty() || trimmed == "list" {
        handle_bg_job_op("list", "", None)
    } else if let Some(rest) = trimmed.strip_prefix("kill ") {
        handle_bg_job_op("kill", rest.trim(), None)
    } else if let Some(rest) = trimmed.strip_prefix("wait ") {
        handle_bg_job_op("wait", rest.trim(), None)
    } else if let Some(rest) = trimmed.strip_prefix("status ") {
        handle_bg_job_op("status", rest.trim(), None)
    } else {
        handle_bg_job_op("status", trimmed, None)
    }
}

fn strip_pwd_sentinel_lines(raw: &str) -> String {
    let mut kept = Vec::new();
    for line in raw.lines() {
        if line.starts_with("__SPAVN_PWD_") && line.contains("__:") {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n")
}

fn read_log_tail_lines(path: &Path, max_lines: usize) -> String {
    let Ok(raw) = fs::read_to_string(path) else {
        return crate::config::tr_en("(henüz çıktı yok)", "(No output yet)").to_owned();
    };
    let cleaned = strip_pwd_sentinel_lines(&raw);
    if cleaned.trim().is_empty() {
        return crate::config::tr_en("(henüz çıktı yok)", "(No output yet)").to_owned();
    };
    let lines: Vec<&str> = cleaned.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// OMP `wait` tool: block until a background job finishes, defaulting to the newest running job.
pub(crate) fn exec_wait(_ctx: &mut ToolContext, args: &Value) -> String {
    let key = get_str_alias(args, &["job_id", "job", "id", "pid"]).trim();
    let timeout_sec = args
        .get("timeout_sec")
        .or_else(|| args.get("timeout"))
        .and_then(Value::as_u64);
    let jobs = list_bg_jobs();
    if jobs.is_empty() {
        return "No background jobs in this session.".to_string();
    }
    let target = if !key.is_empty() {
        key.to_string()
    } else {
        jobs.iter()
            .rev()
            .find(|j| j.exit_code.is_none())
            .map(|j| j.id.clone())
            .unwrap_or_else(|| jobs.last().map(|j| j.id.clone()).unwrap_or_default())
    };
    handle_bg_job_op("wait", &target, timeout_sec)
}

fn handle_bg_job_op(op: &str, job_id_raw: &str, wait_timeout_sec: Option<u64>) -> String {
    let key = job_id_raw.trim();
    match op {
        "list" => {
            let jobs = list_bg_jobs();
            if jobs.is_empty() {
                return "No background jobs in this session.".to_string();
            }
            let mut out = String::from("Background jobs:\n");
            for j in jobs {
                let st = match j.exit_code {
                    None => "running".to_string(),
                    Some(c) => format!("exited ({})", c),
                };
                let cmd_preview: String = j
                    .command
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(72)
                    .collect();
                out.push_str(&format!(
                    "- `{}` (PID {}): {} | {}s | `{}` | log: `{}`\n",
                    j.id,
                    j.pid,
                    st,
                    j.started_at.elapsed().as_secs(),
                    cmd_preview,
                    j.log_path.display()
                ));
            }
            out.trim_end().to_string()
        }
        "status" => {
            let jobs = list_bg_jobs();
            let found = if key.is_empty() {
                jobs.last().cloned()
            } else {
                jobs.into_iter()
                    .find(|j| j.id == key || j.pid.to_string() == key)
            };
            let Some(j) = found else {
                return format!(
                    "Background job `{}` not found. Use `bash({{\"op\":\"list\"}})` to inspect active jobs.",
                    key
                );
            };
            if j.exit_code.is_some() {
                consume_bg_notification(&j.id);
            }
            let st = match j.exit_code {
                None => "running".to_string(),
                Some(c) => format!("exited ({})", c),
            };
            let tail = read_log_tail_lines(&j.log_path, 80);
            format!(
                "Job `{}` (PID {}) — status: {}, elapsed: {}s, log: `{}`\n--- tail (last 80 lines) ---\n{}",
                j.id,
                j.pid,
                st,
                j.started_at.elapsed().as_secs(),
                j.log_path.display(),
                tail
            )
        }
        "wait" => {
            let target_id = {
                let jobs = list_bg_jobs();
                let found = if key.is_empty() {
                    jobs.last().cloned()
                } else {
                    jobs.into_iter()
                        .find(|j| j.id == key || j.pid.to_string() == key)
                };
                let Some(j) = found else {
                    return format!(
                        "Background job `{}` not found. Use `bash({{\"op\":\"list\"}})` to inspect active jobs.",
                        key
                    );
                };
                j.id
            };
            let max_wait = Duration::from_secs(wait_timeout_sec.unwrap_or(300).clamp(1, 3600));
            let wait_start = std::time::Instant::now();
            loop {
                let snapshot = list_bg_jobs().into_iter().find(|j| j.id == target_id);
                let Some(j) = snapshot else {
                    return format!("Background job `{}` no longer exists.", target_id);
                };
                if let Some(code) = j.exit_code {
                    consume_bg_notification(&j.id);
                    let tail = read_log_tail_lines(&j.log_path, 80);
                    return format!(
                        "Job `{}` (PID {}) — status: exited ({}), elapsed: {}s, log: `{}`\n--- tail (last 80 lines) ---\n{}",
                        j.id,
                        j.pid,
                        code,
                        j.started_at.elapsed().as_secs(),
                        j.log_path.display(),
                        tail
                    );
                }
                if crate::is_interrupted() {
                    let tail = read_log_tail_lines(&j.log_path, 40);
                    return format!(
                        "Wait interrupted for `{}` (PID {}); job continues running in background.\n--- latest output ---\n{}",
                        j.id, j.pid, tail
                    );
                }
                if crate::steer_message_count() > 0 {
                    let tail = read_log_tail_lines(&j.log_path, 40);
                    return format!(
                        "Job `{}` (PID {}) — status: running ({}s elapsed, log: `{}`)\nBackgrounded early to handle an incoming message; the command keeps running.\n--- latest output ---\n{}",
                        j.id,
                        j.pid,
                        j.started_at.elapsed().as_secs(),
                        j.log_path.display(),
                        tail
                    );
                }
                if wait_start.elapsed() >= max_wait {
                    let tail = read_log_tail_lines(&j.log_path, 60);
                    return format!(
                        "Job `{}` (PID {}) — status: still running after {}s wait (total elapsed: {}s, log: `{}`).\n--- latest output ---\n{}",
                        j.id,
                        j.pid,
                        max_wait.as_secs(),
                        j.started_at.elapsed().as_secs(),
                        j.log_path.display(),
                        tail
                    );
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        "kill" => {
            let found_pid_id = {
                let Ok(mut guard) = bg_jobs_registry().lock() else {
                    return "Error locking background job registry".to_string();
                };
                let entry = if key.is_empty() {
                    guard.last_mut()
                } else {
                    guard
                        .iter_mut()
                        .find(|j| j.id == key || j.pid.to_string() == key)
                };
                entry.map(|j| {
                    let pid = j.pid;
                    let id = j.id.clone();
                    let log = j.log_path.clone();
                    if j.exit_code.is_none() {
                        j.exit_code = Some(-9);
                    }
                    (id, pid, log)
                })
            };
            let Some((id, pid, log_path)) = found_pid_id else {
                return format!("Background job `{}` not found.", key);
            };
            consume_bg_notification(&id);
            #[cfg(unix)]
            unsafe {
                let pgid = pid as i32;
                let _ = crate::tools::kill(-pgid, 15);
                let _ = crate::tools::kill(pgid, 15);
                std::thread::sleep(std::time::Duration::from_millis(40));
                let _ = crate::tools::kill(-pgid, 9);
                let _ = crate::tools::kill(pgid, 9);
            }
            let tail = read_log_tail_lines(&log_path, 40);
            format!(
                "Killed background job `{}` (PID {}).\n--- final output ---\n{}",
                id, pid, tail
            )
        }
        _ => format!(
            "Unknown bash op `{}` (expected `run`, `status`, `wait`, `list`, or `kill`).",
            op
        ),
    }
}
fn record_denied_shell(
    ctx: &ToolContext,
    policy: &crate::guard::PathPolicy,
    host: &str,
    cmd: &str,
) {
    let action = crate::guard::denied_shell_action(cmd, host, policy);
    if let Ok(mut denied) = ctx.denied_shell_actions.lock() {
        denied.push(action);
    }
}

pub(crate) fn check_bash_gate(
    ctx: &mut ToolContext,
    cmd: &str,
    host: &str,
    cwd: Option<&str>,
) -> Result<(), String> {
    let mut policy = ctx.policy.clone();
    if ctx.last_cwd.is_dir() {
        policy.cwd = ctx.last_cwd.clone();
    }
    if let Some(dir) = cwd.map(str::trim).filter(|d| !d.is_empty()) {
        policy.cwd = policy.resolve(dir);
    }
    let risk = assess_shell_command(cmd, &policy);

    if let ShellRisk::Catastrophic(reason) = &risk {
        return Err(format!(
            "BLOCKED by SPAVN Protected Path Policy: {}",
            reason
        ));
    }

    let denied_conflict = if matches!(risk, ShellRisk::Destructive(_)) {
        ctx.denied_shell_actions
            .lock()
            .ok()
            .and_then(|denied| crate::guard::denied_action_conflict(cmd, host, &denied))
    } else {
        None
    };
    let mut already_approved = false;
    if let Some(target) = denied_conflict {
        if ctx.access != AccessMode::Sovereign {
            if !prompt_user_approval(
                ctx,
                &format!(
                    "{} [{}] — {} {}",
                    crate::config::tr_en("Önceden reddedilen hedef", "Previously declined target"),
                    host,
                    crate::config::tr_en("hedef:", "target:"),
                    target
                ),
                cmd,
            ) {
                record_denied_shell(ctx, &policy, host, cmd);
                return Err(if ctx.access == AccessMode::Safe {
                    "User rejected command in SAFE mode.".to_string()
                } else {
                    "User declined sensitive command in AUTO mode.".to_string()
                });
            }
            if let Ok(mut denied) = ctx.denied_shell_actions.lock() {
                crate::guard::clear_reapproved_denials(&mut denied, cmd, host);
            }
            already_approved = true;
        }
    }

    let auto_sensitive =
        matches!(risk, ShellRisk::Destructive(_)) || crate::config::host_is_sensitive(host);
    match ctx.access {
        AccessMode::Safe => {
            if !already_approved
                && !prompt_user_approval(
                    ctx,
                    &format!(
                        "{} [{}]",
                        crate::config::tr_en("Komut Çalıştırma", "Command Execution"),
                        host
                    ),
                    cmd,
                )
            {
                record_denied_shell(ctx, &policy, host, cmd);
                return Err("User rejected command in SAFE mode.".to_string());
            }
        }
        AccessMode::Auto => {
            if auto_sensitive && !already_approved {
                let reason = match &risk {
                    ShellRisk::Destructive(reason) => reason.clone(),
                    _ => format!(
                        "{}: {}",
                        crate::config::tr_en(
                            "hassas host üzerinde çalıştırma",
                            "running on sensitive host"
                        ),
                        host
                    ),
                };
                if !prompt_user_approval(
                    ctx,
                    &format!(
                        "{} [{}] — {}",
                        crate::config::tr_en("Kritik Komut Onayı", "Critical Command Approval"),
                        host,
                        reason
                    ),
                    cmd,
                ) {
                    record_denied_shell(ctx, &policy, host, cmd);
                    return Err("User declined sensitive command in AUTO mode.".to_string());
                }
            }
        }
        AccessMode::Sovereign => {}
    }

    Ok(())
}

/// Gate for every outbound fetch.
///
/// Three states, in order: `Private` (RFC1918, link-local, IMDS, CGNAT) is refused outright — no
/// prompt can make it safe, and it is where cloud credentials live. `Loopback` needs an explicit
/// `allow_local` from the caller. `Public` asks only in SAFE: reading a public page never touches
/// the workspace, so PLAN (a read-only research phase) needs it as much as CODE does.
pub(crate) fn check_egress_gate(
    ctx: &mut ToolContext,
    url: &str,
    allow_local: bool,
) -> Option<String> {
    use crate::guard::{classify_egress, EgressTarget};
    let target = match classify_egress(url) {
        Some(t) => t,
        None => {
            return Some(format!(
                "{}: {}",
                crate::config::tr_en(
                    "BLOCKED by SPAVN Egress Policy",
                    "BLOCKED by SPAVN Egress Policy"
                ),
                crate::config::tr_en(
                    "{0} geçerli bir genel hedef olarak ayrıştırılamadı.",
                    "{0} could not be parsed as a valid public target."
                )
                .replace("{0}", url)
            ));
        }
    };
    match target {
        EgressTarget::Private => Some(format!(
            "{}: {}",
            crate::config::tr_en(
                "BLOCKED by SPAVN Egress Policy",
                "BLOCKED by SPAVN Egress Policy"
            ),
            crate::config::tr_en(
                "{0} özel/link-local bir adres hedefliyor.",
                "{0} targets a private/link-local address."
            )
            .replace("{0}", url)
        )),
        EgressTarget::Loopback => {
            if allow_local {
                return None;
            }
            Some(format!(
                "{}: {}",
                crate::config::tr_en(
                    "BLOCKED by SPAVN Egress Policy",
                    "BLOCKED by SPAVN Egress Policy"
                ),
                crate::config::tr_en(
                    "{0} loopback adresi; `allow_local: true` olmadan açılmaz.",
                    "{0} is a loopback address; not opened without `allow_local: true`."
                )
                .replace("{0}", url)
            ))
        }
        EgressTarget::Public => {
            // A sub-agent has no terminal: prompting would resolve to "no" and cost it the
            // only tool that can reach documentation, so policy alone decides there.
            let needs_prompt = ctx.can_prompt && ctx.access == AccessMode::Safe;
            if needs_prompt
                && !prompt_user_approval(
                    ctx,
                    crate::config::tr_en("Web erişimi (fetch)", "Web access (fetch)"),
                    url,
                )
            {
                return Some(
                    crate::config::tr_en(
                        "Web fetch reddedildi (onay yok). Sayfa OKUNMADI; içeriği hakkında tahmin yürütme, kullanıcıya okunamadığını söyle.",
                        "Web fetch rejected (no approval). The page was NOT read; do not guess its contents, tell the user it could not be read.",
                    )
                    .to_owned(),
                );
            }
            None
        }
    }
}

/// Bash Interceptor: blocks standalone shell commands (`grep -rn`, `find`, `cat`,
/// `sed -n`, `head`, `tail`) when the dedicated built-in tool (`search`, `glob`, `read`)
/// handles the request faster, respects ignore globs (`node_modules`, `target`, `.git`),
/// and never stalls the turn for 120s.
pub(crate) fn intercept_shell_anti_pattern(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Only a lone command (after any `cd`), optionally piped into a pager, has a built-in
    // equivalent. Rejecting a longer script would also drop the commands that follow.
    let clean_for_check = trimmed.replace("2>/dev/null", "").replace("2>&1", "");
    let mut stages = crate::harness::split_compound_command(&clean_for_check)
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .skip_while(|s| s.split_whitespace().next() == Some("cd"));
    let first_seg = stages.next()?.trim().to_string();
    let only_pager_pipe = match (stages.next(), stages.next()) {
        (None, _) => true,
        (Some(next), None) => {
            let at = next.as_ptr() as usize - clean_for_check.as_ptr() as usize;
            let before = &clean_for_check[..at];
            before.ends_with('|')
                && !before.ends_with("||")
                && matches!(next.split_whitespace().next(), Some("head" | "tail" | "wc"))
        }
        _ => false,
    };
    if !only_pager_pipe {
        return None;
    }
    let mut tokens: Vec<&str> = first_seg.split_whitespace().collect();
    // Strip leading VAR=VALUE environment assignments (e.g. `LC_ALL=C grep -rn ...`).
    while let Some(first_tok) = tokens.first() {
        if let Some((k, _)) = first_tok.split_once('=') {
            if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                tokens.remove(0);
                continue;
            }
        }
        break;
    }
    let &bin = tokens.first()?;
    match bin {
        "grep" | "egrep" | "fgrep" | "rg" | "ripgrep" | "ag" | "ack" => {
            let is_recursive = matches!(bin, "rg" | "ripgrep" | "ag" | "ack")
                || tokens.iter().skip(1).any(|t| match t.strip_prefix("--") {
                    Some(long) => matches!(long, "recursive" | "dereference-recursive"),
                    None => t.starts_with('-') && t.contains(['r', 'R']),
                });
            if is_recursive {
                return Some(
                    "[SPAVN Bash Interceptor]: Blocked standalone `grep`/`rg` in `bash` (walks `node_modules`/build artifacts and causes timeouts). Use the built-in `search` tool (`search({\"pattern\": \"...\", \"path\": \"...\"})`), which automatically skips ignored directories and caps per-file matches."
                        .to_string(),
                );
            }
        }
        "find" | "fd" | "locate" => {
            let has_action = tokens
                .iter()
                .any(|&t| matches!(t, "-exec" | "-delete" | "-ok" | "-print0" | "-x" | "-X"));
            if !has_action {
                return Some(
                    "[SPAVN Bash Interceptor]: Blocked standalone `find`/`fd` in `bash`. Use the built-in `glob` tool (`glob({\"pattern\": \"**/*...\", \"path\": \"...\"})`) which automatically skips `node_modules`, `target`, and `.git`."
                        .to_string(),
                );
            }
        }
        "cat" | "head" | "tail" | "less" | "more" | "bat" | "sed" => {
            let has_complex_ops = first_seg.contains('>')
                || first_seg.contains('<')
                || first_seg.contains("&&")
                || first_seg.contains("||")
                || first_seg.contains(';')
                || first_seg.contains("$(");
            let is_sed_in_place =
                bin == "sed" && tokens.iter().skip(1).any(|t| t.starts_with("-i"));
            if !has_complex_ops && !is_sed_in_place && tokens.len() >= 2 {
                return Some(format!(
                    "[SPAVN Bash Interceptor]: Blocked standalone `{}` in `bash`. Use the built-in `read` tool with line ranges (`read({{\"path\": \"file:start-end\"}})`) instead of shelling out.",
                    bin
                ));
            }
        }
        "perl" => {
            let is_in_place = tokens.iter().skip(1).any(|t| {
                t.starts_with("-i") || t.contains("i") && t.starts_with('-') && !t.starts_with("--")
            });
            if is_in_place {
                return Some(
                    "[SPAVN Bash Interceptor]: Blocked `perl -i` in-place edit in `bash`. Use the built-in `edit` tool (supports multi-hunk atomic edits and `[path#TAG]` verification)."
                        .to_string(),
                );
            }
        }
        "awk" => {
            let is_in_place = first_seg.contains("-i inplace") || first_seg.contains("-i\tinplace");
            if is_in_place {
                return Some(
                    "[SPAVN Bash Interceptor]: Blocked `awk -i inplace` edit in `bash`. Use the built-in `edit` tool."
                        .to_string(),
                );
            }
        }
        _ => {}
    }
    None
}

pub(crate) fn exec_bash(ctx: &mut ToolContext, args: &Value) -> String {
    let command = get_str_alias(args, &["command", "cmd", "script", "shell"]);
    let op = get_str_alias(args, &["op", "action"]).to_ascii_lowercase();
    let job_id_arg = get_str_alias(args, &["job_id", "job", "id", "pid"]);
    let requested_timeout_opt = args
        .get("timeout_sec")
        .or_else(|| args.get("timeout"))
        .and_then(|v| v.as_u64());
    if matches!(op.as_str(), "status" | "wait" | "list" | "kill")
        || (command.trim().is_empty() && !job_id_arg.is_empty())
    {
        let effective_op = if op.is_empty() { "status" } else { op.as_str() };
        return handle_bg_job_op(effective_op, job_id_arg, requested_timeout_opt);
    }
    if command.trim().is_empty() {
        return "bash error: missing required 'command' parameter; nothing was run.".to_string();
    }
    let explicit_host = get_str_alias(args, &["host", "target"]);
    let host = if explicit_host.is_empty() {
        ctx.default_host.clone()
    } else {
        explicit_host.to_string()
    };
    // Must run before the gate: the gate *displays* the host, and a poisoned alias would be
    // approved as text and then executed as an `ssh` option.
    if let Err(blocked) = validate_host_arg(&host) {
        return blocked;
    }
    let cwd = args.get("cwd").and_then(|v| v.as_str());
    let guard_root = match cwd {
        Some(c) => {
            let path = crate::config::expand_user_path(c);
            if path.is_absolute() {
                path
            } else {
                ctx.effective_workspace_cwd().join(path)
            }
        }
        None => ctx.effective_workspace_cwd(),
    };
    if let Err(blocked) = crate::harness::path_guard::guard_shell_command(&guard_root, command) {
        return blocked;
    }
    let user_cfg = crate::config::load_user_config();
    let (hard_timeout_sec, clamp_notice) = crate::tools::clamp_tool_timeout(
        "bash",
        requested_timeout_opt,
        user_cfg.tools_max_timeout_sec,
    );
    let background = args
        .get("background")
        .or_else(|| args.get("async"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let auto_bg_sec = args
        .get("auto_background_sec")
        .and_then(|v| v.as_u64())
        .unwrap_or(user_cfg.bash_auto_background_sec);
    let auto_bg_ms = if user_cfg.bash_auto_background
        && auto_bg_sec > 0
        && hard_timeout_sec.map_or(true, |t| t > auto_bg_sec)
    {
        Some(crate::tools::compute_auto_background_ms(
            auto_bg_sec.saturating_mul(1000),
            hard_timeout_sec.map(|t| t.saturating_mul(1000)),
        ))
    } else {
        None
    };
    let lang = get_str_alias(args, &["lang", "language", "runtime"]).to_ascii_lowercase();
    let script_interp: Option<&'static str> = match lang.as_str() {
        "py" | "python" | "python3" => Some(crate::config::python_bin()),
        "js" | "javascript" | "node" => Some("node"),
        _ => None,
    };
    if let Err(blocked) = check_bash_gate(ctx, command, &host, cwd) {
        return blocked;
    }
    if script_interp.is_some()
        && ctx.access == AccessMode::Auto
        && (command.contains("subprocess")
            || command.contains("os.system")
            || command.contains("os.popen")
            || command.contains("os.exec")
            || command.contains("os.remove")
            || command.contains("os.unlink")
            || command.contains("os.rmdir")
            || command.contains("shutil.rmtree")
            || command.contains("child_process")
            || command.contains("execSync")
            || command.contains("spawnSync")
            || command.contains("rmSync")
            || command.contains("unlinkSync")
            || command.contains("rmdirSync")
            || command.contains("fs.rm(")
            || command.contains("fs.unlink(")
            || command.contains("fs.rmdir("))
        && !prompt_user_approval(
            ctx,
            &format!("Sensitive Script ({}) [{}]", lang, host),
            &command.chars().take(300).collect::<String>(),
        )
    {
        let policy = if ctx.last_cwd.is_dir() {
            let mut p = ctx.policy.clone();
            p.cwd = ctx.last_cwd.clone();
            p
        } else {
            ctx.policy.clone()
        };
        record_denied_shell(ctx, &policy, &host, command);
        return "User declined sensitive script execution in AUTO mode.".to_string();
    }
    if let Some(intercept_msg) = intercept_shell_anti_pattern(command) {
        return intercept_msg;
    }
    // `edit`/`write` audit themselves; a config rewritten over `ssh … python3 - <<PY` or a model
    // deleted with `rm` used to leave no trace, so "who changed this?" had no answer.
    if crate::spavn_engine::shell_command_mutates(command) {
        crate::spavn_engine::record_audit_action(
            "shell_exec",
            &ctx.current_model,
            &host,
            &crate::session::one_line(command, 240),
            0,
            0,
            &ctx.current_prompt,
        );
    }

    if !ctx.last_cwd.is_dir() {
        ctx.last_cwd = ctx.policy.cwd.clone();
    }
    let effective_local_cwd: PathBuf =
        if let Some(dir) = cwd.map(str::trim).filter(|d| !d.is_empty()) {
            let expanded = expand_tilde(dir);
            let resolved = if expanded.is_absolute() {
                expanded
            } else {
                ctx.last_cwd.join(expanded)
            };
            if resolved.is_dir() {
                resolved
            } else {
                ctx.last_cwd.clone()
            }
        } else {
            ctx.last_cwd.clone()
        };

    let go_test_timeout_sec = hard_timeout_sec
        .map(|t| t.saturating_sub(5).clamp(15, 120))
        .unwrap_or(120);
    let effective_command = if script_interp.is_none() {
        inject_go_test_default_timeout(command, go_test_timeout_sec)
    } else {
        command.to_string()
    };
    let command = effective_command.as_str();

    let pwd_sentinel = format!("__SPAVN_PWD_{}__", std::process::id());
    let mut used_pwd_wrapper = false;

    let mut cmd_obj = if host != "local" && !host.is_empty() {
        if ctx.sandbox {
            return "Sandbox error: remote SSH host execution is blocked under --sandbox."
                .to_string();
        }
        let ssh_target = resolve_ssh_target(&host);
        let remote_cmd = if let Some(dir) = cwd {
            format!("cd {} && {}", shell_quote_remote_path(dir), command)
        } else {
            command.to_string()
        };
        let mut c = Command::new("ssh");
        c.args(["-o", "ConnectTimeout=8", &ssh_target, &remote_cmd]);
        c
    } else if let Some(interp) = script_interp {
        let mut c = if ctx.sandbox {
            match sandboxed_command(&ctx.policy.cwd, interp, &["-"]) {
                Ok(c) => c,
                Err(e) => return e,
            }
        } else {
            let mut c = Command::new(interp);
            c.arg("-");
            c
        };
        let home = home_dir();
        let extra_dirs = [
            home.join(".cargo/bin"),
            home.join(".local/bin"),
            home.join("bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ];
        let cur_path = std::env::var_os("PATH").unwrap_or_default();
        if let Some(path) = path_with_extra_dirs(&extra_dirs, &cur_path) {
            c.env("PATH", path);
        }
        if effective_local_cwd.is_dir() {
            c.current_dir(&effective_local_cwd);
        } else if ctx.policy.cwd.is_dir() {
            c.current_dir(&ctx.policy.cwd);
        }
        apply_non_interactive_env(&mut c);
        if ctx.sandbox {
            apply_sandbox_env(&mut c);
        }
        c
    } else {
        let shell_bin = crate::config::shell_bin();
        let low_shell = shell_bin.to_ascii_lowercase();
        let is_posix_shell = !low_shell.contains("pwsh")
            && !low_shell.contains("powershell")
            && !low_shell.ends_with("cmd.exe")
            && low_shell != "cmd";
        let wrapped_cmd = if is_posix_shell && !background {
            used_pwd_wrapper = true;
            format!(
                "{}\n__spavn_ec=$?; set +e +u 2>/dev/null || true; printf '\\n{}:%d:%s\\n' \"$__spavn_ec\" \"$(pwd -P 2>/dev/null || pwd)\"; exit $__spavn_ec",
                command, pwd_sentinel
            )
        } else {
            command.to_string()
        };
        let mut c = if ctx.sandbox && is_posix_shell {
            match sandboxed_command(&ctx.policy.cwd, &shell_bin, &["-c", &wrapped_cmd]) {
                Ok(c) => c,
                Err(e) => return e,
            }
        } else if ctx.sandbox && cfg!(windows) {
            let res = if low_shell.contains("pwsh") || low_shell.contains("powershell") {
                sandboxed_command(
                    &ctx.policy.cwd,
                    &shell_bin,
                    &[
                        "-NoLogo",
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        command,
                    ],
                )
            } else if low_shell.ends_with("cmd.exe") || low_shell == "cmd" {
                sandboxed_command(&ctx.policy.cwd, &shell_bin, &["/C", command])
            } else {
                sandboxed_command(&ctx.policy.cwd, &shell_bin, &["-c", &wrapped_cmd])
            };
            match res {
                Ok(c) => c,
                Err(e) => return e,
            }
        } else if ctx.sandbox {
            return "BLOCKED by --sandbox: only POSIX shells can be sandboxed; set SPAVN_SHELL to bash/zsh/sh.".to_string();
        } else if cfg!(target_os = "macos")
            && ctx.access == AccessMode::Safe
            && Path::new("/usr/bin/sandbox-exec").exists()
        {
            let profile = build_macos_sandbox_profile(&ctx.policy.cwd, false);
            let mut sb = Command::new("/usr/bin/sandbox-exec");
            sb.args(["-p", &profile, &shell_bin, "-c", &wrapped_cmd]);
            sb
        } else {
            let mut sh = Command::new(&shell_bin);
            if low_shell.contains("pwsh") || low_shell.contains("powershell") {
                sh.args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    command,
                ]);
            } else if low_shell.ends_with("cmd.exe") || low_shell == "cmd" {
                sh.args(["/C", command]);
            } else {
                sh.args(["-c", &wrapped_cmd]);
            }
            sh
        };
        let home = home_dir();
        let extra_dirs = [
            home.join(".cargo/bin"),
            home.join(".local/bin"),
            home.join("bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ];
        let cur_path = std::env::var_os("PATH").unwrap_or_default();
        if let Some(path) = path_with_extra_dirs(&extra_dirs, &cur_path) {
            c.env("PATH", path);
        }
        if effective_local_cwd.is_dir() {
            c.current_dir(&effective_local_cwd);
        } else if ctx.policy.cwd.is_dir() {
            c.current_dir(&ctx.policy.cwd);
        }
        apply_non_interactive_env(&mut c);
        if ctx.sandbox {
            apply_sandbox_env(&mut c);
        }
        c
    };

    if background {
        let (log_path, log_file) = match allocate_bg_log_file(ctx.tool_step_counter) {
            Ok(pair) => pair,
            Err(err_msg) => return err_msg,
        };
        cmd_obj.stdin(std::process::Stdio::null());
        if let Ok(err_file) = log_file.try_clone() {
            cmd_obj
                .stdout(std::process::Stdio::from(log_file))
                .stderr(std::process::Stdio::from(err_file));
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd_obj.pre_exec(|| {
                    crate::tools::setsid_and_cloexec();
                    Ok(())
                });
            }
        }
        crate::tools::detach_console(&mut cmd_obj);
        crate::tools::drop_inherited_fds(&mut cmd_obj);
        return match cmd_obj.spawn() {
            Ok(child) => {
                let pid = child.id();
                let started_at = Instant::now();
                let job_id = register_and_monitor_bg_child(
                    child,
                    pid,
                    command.to_string(),
                    log_path.clone(),
                    started_at,
                    hard_timeout_sec,
                    None,
                );
                let mut msg = format!(
                    "Background job `{}` started (PID: {}). Output is streaming to `{}` — inspect, wait, or stop with `bash({{\"op\":\"status\",\"job_id\":\"{}\"}})`, `bash({{\"op\":\"wait\",\"job_id\":\"{}\"}})`, or `bash({{\"op\":\"kill\",\"job_id\":\"{}\"}})`.",
                    job_id,
                    pid,
                    log_path.display(),
                    job_id,
                    job_id,
                    job_id
                );
                if let Some(notice) = clamp_notice {
                    msg.push_str(&format!("\n[{}]", notice));
                }
                msg
            }
            Err(e) => format!("Background spawn error: {}", e),
        };
    }

    let stdin_payload = script_interp.map(|_| command.as_bytes());
    let exec_started = Instant::now();
    match run_bash_with_omp_lifecycle(
        cmd_obj,
        command,
        ctx.tool_step_counter,
        hard_timeout_sec,
        auto_bg_ms,
        stdin_payload,
    ) {
        Ok(BashLifecycleOutcome::Completed {
            mut code,
            stdout,
            stderr,
            timed_out,
            aborted,
        }) => {
            let mut out_str = String::from_utf8_lossy(&stdout).to_string();
            if used_pwd_wrapper {
                let marker_prefix = format!("{}:", pwd_sentinel);
                if let Some(pos) = out_str.rfind(&marker_prefix) {
                    let after = &out_str[pos + marker_prefix.len()..];
                    let line_end = after.find('\n').unwrap_or(after.len());
                    let payload = after[..line_end].trim_end_matches('\r');
                    if let Some((ec_str, pwd_str)) = payload.split_once(':') {
                        if let Ok(parsed_ec) = ec_str.trim().parse::<i32>() {
                            code = parsed_ec;
                        }
                        let new_pwd = PathBuf::from(pwd_str.trim());
                        if new_pwd.is_dir() {
                            ctx.last_cwd = new_pwd;
                        }
                    }
                    let cut_start = if pos > 0 && out_str.as_bytes()[pos - 1] == b'\n' {
                        pos - 1
                    } else {
                        pos
                    };
                    out_str.truncate(cut_start);
                }
            }
            let mut combined = collapse_binary_noise_lines(&out_str);
            let err = collapse_binary_noise_lines(&String::from_utf8_lossy(&stderr));
            if !err.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&err);
            }
            let wall_ms = exec_started.elapsed().as_millis() as u64;
            if !timed_out && !aborted && wall_ms >= 30_000 {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&format!(
                    "[Wall time: {:.1}s]",
                    exec_started.elapsed().as_secs_f64()
                ));
            }
            if let Some(notice) = clamp_notice {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&format!("[{}]", notice));
            }
            if aborted {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str("[Command aborted]");
            } else if timed_out {
                let output_is_empty = combined.trim().is_empty();
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                let sec_label = hard_timeout_sec.unwrap_or(300);
                combined.push_str(&format_timeout_notice(sec_label, output_is_empty));
            }
            let error_snippets = if !timed_out
                && !aborted
                && (host == "local" || host.is_empty())
                && (code != 0 || has_compiler_or_test_error_signature(&combined))
            {
                extract_compiler_error_snippets(
                    &ctx.last_cwd,
                    &combined,
                    Some(&mut ctx.read_mtimes),
                )
            } else {
                String::new()
            };
            // Same head/tail splice as every other tool, just with the tighter bash budget.
            combined = crate::spill::clamp_with_budget(
                &format!("bash-{command}"),
                combined,
                crate::spill::BASH_RESULT_BUDGET,
            );
            if !error_snippets.is_empty() && !combined.contains("<auto_error_context>") {
                combined.push_str(&error_snippets);
            }
            if (host == "local" || host.is_empty()) && ctx.last_cwd != ctx.policy.cwd {
                let ws_canon = ctx
                    .policy
                    .cwd
                    .canonicalize()
                    .unwrap_or_else(|_| ctx.policy.cwd.clone());
                let cur_canon = ctx
                    .last_cwd
                    .canonicalize()
                    .unwrap_or_else(|_| ctx.last_cwd.clone());
                if cur_canon != ws_canon {
                    if !combined.is_empty() && !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    combined.push_str(&format!("[SPAVN Shell CWD: {}]", ctx.last_cwd.display()));
                }
            }
            if combined.trim().is_empty() {
                format!("(exit code {})", code)
            } else if code != 0 && !combined.contains("(exit code ") {
                format!("{}\n(exit code {})", combined, code)
            } else {
                combined
            }
        }
        Ok(BashLifecycleOutcome::PromotedToBackground {
            job_id,
            pid,
            log_path,
            partial_output,
            reason,
        }) => {
            let mut out = strip_pwd_sentinel_lines(&collapse_binary_noise_lines(&partial_output))
                .trim_end()
                .to_string();
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            if let Some(notice) = clamp_notice {
                out.push_str(&format!("[{}]\n", notice));
            }
            let timeout_desc = match hard_timeout_sec {
                Some(s) => format!("hard timeout: {}s", s),
                None => "hard timeout: disabled".to_string(),
            };
            match reason {
                BgPromotionReason::Steer => {
                    out.push_str("Backgrounded early to handle an incoming message; the command keeps running.\n");
                    out.push_str(&format!(
                        "[Job `{}` (PID {}, {}) continues in background — log: `{}`. Use `bash({{\"op\":\"status\",\"job_id\":\"{}\"}})`, `bash({{\"op\":\"wait\",\"job_id\":\"{}\"}})`, or `bash({{\"op\":\"kill\",\"job_id\":\"{}\"}})`.]",
                        job_id,
                        pid,
                        timeout_desc,
                        log_path.display(),
                        job_id,
                        job_id,
                        job_id
                    ));
                }
                BgPromotionReason::AutoThreshold { elapsed_sec } => {
                    out.push_str(&format!(
                        "[SPAVN Auto-Background: Command still running after {}s → promoted to background job `{}` (PID {}, {}). Output is streaming to `{}` — use `bash({{\"op\":\"wait\",\"job_id\":\"{}\"}})` to await completion, `bash({{\"op\":\"status\",\"job_id\":\"{}\"}})` to inspect progress, or `bash({{\"op\":\"kill\",\"job_id\":\"{}\"}})` to terminate.]",
                        elapsed_sec,
                        job_id,
                        pid,
                        timeout_desc,
                        log_path.display(),
                        job_id,
                        job_id,
                        job_id
                    ));
                }
            }
            out
        }
        Err(e) => format!("Execution error: {}", e),
    }
}

enum BgPromotionReason {
    Steer,
    AutoThreshold { elapsed_sec: u64 },
}

enum BashLifecycleOutcome {
    Completed {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        timed_out: bool,
        aborted: bool,
    },
    PromotedToBackground {
        job_id: String,
        pid: u32,
        log_path: PathBuf,
        partial_output: String,
        reason: BgPromotionReason,
    },
}

struct LiveStreamTap {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    combined: Vec<u8>,
    log_file: Option<fs::File>,
}

fn allocate_bg_log_file(step_counter: usize) -> Result<(PathBuf, fs::File), String> {
    let log_dir = crate::config::spavn_dir().join("bg");
    let _ = fs::create_dir_all(&log_dir);
    crate::config::set_owner_only_mode(&log_dir, 0o700);
    for attempt in 0..8u32 {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos().wrapping_add(attempt))
            .unwrap_or(attempt);
        let log_path = log_dir.join(format!(
            "bg-{}-{}-{:09}.log",
            std::process::id(),
            step_counter,
            nonce
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&log_path)
        {
            Ok(f) => {
                crate::config::set_owner_only_mode(&log_path, 0o600);
                return Ok((log_path, f));
            }
            Err(_) if attempt < 7 => continue,
            Err(e) => return Err(format!("Background spawn error: cannot create log: {}", e)),
        }
    }
    Err("Background spawn error: could not allocate unique log file".to_string())
}

fn spawn_tap_reader<R: Read + Send + 'static>(
    mut reader: R,
    tap: Arc<Mutex<LiveStreamTap>>,
    is_stderr: bool,
) -> std::thread::JoinHandle<()> {
    const MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if let Ok(mut guard) = tap.lock() {
                        let target = if is_stderr {
                            &mut guard.stderr
                        } else {
                            &mut guard.stdout
                        };
                        if target.len() < MAX_CAPTURE_BYTES {
                            let take = (MAX_CAPTURE_BYTES - target.len()).min(n);
                            target.extend_from_slice(&chunk[..take]);
                        }
                        if guard.combined.len() < MAX_CAPTURE_BYTES {
                            let take = (MAX_CAPTURE_BYTES - guard.combined.len()).min(n);
                            guard.combined.extend_from_slice(&chunk[..take]);
                        }
                        if let Some(ref mut f) = guard.log_file {
                            let _ = f.write_all(&chunk[..n]);
                            let _ = f.flush();
                        }
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

/// Prepends the existing `extra` dirs missing from `cur`, using the platform's `PATH` separator.
/// `None` leaves the inherited `PATH` untouched.
fn path_with_extra_dirs(extra: &[PathBuf], cur: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
    let current: Vec<PathBuf> = std::env::split_paths(cur)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    let mut parts: Vec<PathBuf> = extra
        .iter()
        .filter(|d| d.is_dir() && !current.contains(d))
        .cloned()
        .collect();
    if parts.is_empty() {
        return None;
    }
    parts.extend(current);
    std::env::join_paths(parts).ok()
}

fn kill_child_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        let pgid = child.id() as i32;
        let _ = crate::tools::kill(-pgid, 15);
        let _ = crate::tools::kill(pgid, 15);
        std::thread::sleep(Duration::from_millis(30));
        let _ = crate::tools::kill(-pgid, 9);
        let _ = crate::tools::kill(pgid, 9);
    }
    crate::tools::kill_group(child);
}

fn register_and_monitor_bg_child(
    mut child: std::process::Child,
    pid: u32,
    command: String,
    log_path: PathBuf,
    started_at: Instant,
    hard_timeout_sec: Option<u64>,
    tap_handles: Option<TapHandles>,
) -> String {
    let seq = BG_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let job_id = format!("bg_{}", seq);
    let entry = BgJobEntry {
        id: job_id.clone(),
        pid,
        command: command.clone(),
        log_path: log_path.clone(),
        started_at,
        exit_code: None,
    };
    if let Ok(mut guard) = bg_jobs_registry().lock() {
        guard.push(entry);
    }
    let job_id_wait = job_id.clone();
    std::thread::spawn(move || {
        let hard_deadline = hard_timeout_sec.map(|s| started_at + Duration::from_secs(s));
        let mut timed_out = false;
        let code = loop {
            match child.try_wait() {
                Ok(Some(st)) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::process::ExitStatusExt;
                        break st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0));
                    }
                    #[cfg(not(unix))]
                    {
                        break st.code().unwrap_or(-1);
                    }
                }
                Ok(None) => {
                    if let Some(dl) = hard_deadline {
                        if Instant::now() >= dl {
                            timed_out = true;
                            kill_child_process_group(&mut child);
                            break -1;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
                Err(_) => break -1,
            }
        };
        if let Some((tap, out_h, err_h)) = tap_handles {
            if let Some(h) = out_h {
                let _ = h.join();
            }
            if let Some(h) = err_h {
                let _ = h.join();
            }
            if timed_out {
                let empty = fs::metadata(&log_path)
                    .map(|m| m.len() == 0)
                    .unwrap_or(false);
                if let Ok(mut guard) = tap.lock() {
                    if let Some(ref mut f) = guard.log_file {
                        let _ = writeln!(
                            f,
                            "\n{}",
                            format_timeout_notice(hard_timeout_sec.unwrap_or(300), empty)
                        );
                        let _ = f.flush();
                    }
                }
            }
        } else if timed_out {
            let empty = fs::metadata(&log_path)
                .map(|m| m.len() == 0)
                .unwrap_or(false);
            if let Ok(mut f) = fs::OpenOptions::new().append(true).open(&log_path) {
                let _ = writeln!(
                    f,
                    "\n{}",
                    format_timeout_notice(hard_timeout_sec.unwrap_or(300), empty)
                );
            }
        }
        let was_already_killed = {
            let mut already_done = false;
            if let Ok(mut guard) = bg_jobs_registry().lock() {
                if let Some(e) = guard
                    .iter_mut()
                    .find(|j| j.id == job_id_wait && j.pid == pid)
                {
                    if e.exit_code.is_some() {
                        already_done = true;
                    } else {
                        e.exit_code = Some(code);
                    }
                }
            }
            already_done
        };
        if !was_already_killed {
            let tail_preview = read_log_tail_lines(&log_path, 40);
            if let Ok(mut q) = BG_NOTIFICATIONS.lock() {
                q.push(BgJobCompletionNotice {
                    job_id: job_id_wait,
                    pid,
                    command,
                    exit_code: code,
                    timed_out,
                    elapsed_sec: started_at.elapsed().as_secs(),
                    log_path,
                    tail_preview,
                });
            }
        }
    });
    job_id
}

/// Waits for a reader thread, but only until `deadline`. A background process that inherited the
/// pipe (`npm run dev &`) keeps it open long after the command itself is gone; what was read so far
/// is already in the tap.
fn join_reader(handle: Option<std::thread::JoinHandle<()>>, deadline: Instant) {
    let Some(handle) = handle else { return };
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = handle.join();
}

fn run_bash_with_omp_lifecycle(
    mut cmd: Command,
    command_str: &str,
    step_counter: usize,
    hard_timeout_sec: Option<u64>,
    auto_bg_ms: Option<u64>,
    stdin_bytes: Option<&[u8]>,
) -> Result<BashLifecycleOutcome, String> {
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
                crate::tools::setsid_and_cloexec();
                Ok(())
            });
        }
    }
    crate::tools::detach_console(&mut cmd);
    crate::tools::drop_inherited_fds(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("Failed to spawn: {}", e))?;
    if let Some(payload) = stdin_bytes {
        if let Some(mut child_stdin) = child.stdin.take() {
            let payload_vec = payload.to_vec();
            std::thread::spawn(move || {
                let _ = child_stdin.write_all(&payload_vec);
                let _ = child_stdin.flush();
            });
        }
    }
    let tap = Arc::new(Mutex::new(LiveStreamTap {
        stdout: Vec::new(),
        stderr: Vec::new(),
        combined: Vec::new(),
        log_file: None,
    }));
    let out_handle = child
        .stdout
        .take()
        .map(|s| spawn_tap_reader(s, Arc::clone(&tap), false));
    let err_handle = child
        .stderr
        .take()
        .map(|s| spawn_tap_reader(s, Arc::clone(&tap), true));

    let started_at = Instant::now();
    let hard_deadline = hard_timeout_sec.map(|s| started_at + Duration::from_secs(s));
    let auto_bg_deadline = auto_bg_ms
        .filter(|&ms| ms > 0)
        .map(|ms| started_at + Duration::from_millis(ms));

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let grace = Instant::now() + crate::tools::PIPE_GRACE;
                join_reader(out_handle, grace);
                join_reader(err_handle, grace);
                #[cfg(unix)]
                let code = {
                    use std::os::unix::process::ExitStatusExt;
                    status
                        .code()
                        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
                };
                #[cfg(not(unix))]
                let code = status.code().unwrap_or(-1);
                let (stdout, stderr) = if let Ok(mut g) = tap.lock() {
                    (std::mem::take(&mut g.stdout), std::mem::take(&mut g.stderr))
                } else {
                    (Vec::new(), Vec::new())
                };
                return Ok(BashLifecycleOutcome::Completed {
                    code,
                    stdout,
                    stderr,
                    timed_out: false,
                    aborted: false,
                });
            }
            Ok(None) => {
                if crate::is_interrupted() {
                    kill_child_process_group(&mut child);
                    let grace = Instant::now() + crate::tools::PIPE_GRACE;
                    join_reader(out_handle, grace);
                    join_reader(err_handle, grace);
                    let (stdout, stderr) = if let Ok(mut g) = tap.lock() {
                        (std::mem::take(&mut g.stdout), std::mem::take(&mut g.stderr))
                    } else {
                        (Vec::new(), Vec::new())
                    };
                    return Ok(BashLifecycleOutcome::Completed {
                        code: 130,
                        stdout,
                        stderr,
                        timed_out: false,
                        aborted: true,
                    });
                }
                let steer_pending = crate::steer_message_count() > 0;
                let auto_bg_hit = auto_bg_deadline.is_some_and(|dl| Instant::now() >= dl);
                if steer_pending || auto_bg_hit {
                    if let Ok((log_path, mut log_file)) = allocate_bg_log_file(step_counter) {
                        let partial_output = if let Ok(mut g) = tap.lock() {
                            if !g.combined.is_empty() {
                                let _ = log_file.write_all(&g.combined);
                                let _ = log_file.flush();
                            }
                            let preview = String::from_utf8_lossy(&g.combined).to_string();
                            g.log_file = Some(log_file);
                            preview
                        } else {
                            String::new()
                        };
                        let pid = child.id();
                        let elapsed_sec = started_at.elapsed().as_secs();
                        let job_id = register_and_monitor_bg_child(
                            child,
                            pid,
                            command_str.to_string(),
                            log_path.clone(),
                            started_at,
                            hard_timeout_sec,
                            Some((Arc::clone(&tap), out_handle, err_handle)),
                        );
                        let reason = if steer_pending {
                            BgPromotionReason::Steer
                        } else {
                            BgPromotionReason::AutoThreshold { elapsed_sec }
                        };
                        return Ok(BashLifecycleOutcome::PromotedToBackground {
                            job_id,
                            pid,
                            log_path,
                            partial_output,
                            reason,
                        });
                    }
                }
                if let Some(dl) = hard_deadline {
                    if Instant::now() >= dl {
                        kill_child_process_group(&mut child);
                        let grace = Instant::now() + crate::tools::PIPE_GRACE;
                        join_reader(out_handle, grace);
                        join_reader(err_handle, grace);
                        let (stdout, stderr) = if let Ok(mut g) = tap.lock() {
                            (std::mem::take(&mut g.stdout), std::mem::take(&mut g.stderr))
                        } else {
                            (Vec::new(), Vec::new())
                        };
                        return Ok(BashLifecycleOutcome::Completed {
                            code: -1,
                            stdout,
                            stderr,
                            timed_out: true,
                            aborted: false,
                        });
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("Wait error: {}", e)),
        }
    }
}

/// Replaces lines corrupted by raw binary decoding (`\u{FFFD}`, NUL or C1 control bursts)
/// with a compact `[... N binary line(s) omitted ...]` summary so binary dumps never
/// garble the HUD rail or pollute model context.
fn collapse_binary_noise_lines(text: &str) -> String {
    if !text.contains('\u{fffd}') && !text.contains('\0') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut omitted = 0usize;
    for line in text.lines() {
        if crate::hud::toolcard::is_binary_noise_line(line) {
            omitted += 1;
            continue;
        }
        if omitted > 0 {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("[... {} binary line(s) omitted ...]", omitted));
            omitted = 0;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    if omitted > 0 {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("[... {} binary line(s) omitted ...]", omitted));
    }
    if text.ends_with('\n') && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Secret environment variables stripped from sandboxed child shell/script processes
/// so provider credentials stay strictly on the host.
pub(crate) const SANDBOX_SCRUBBED_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
    "GROQ_API_KEY",
    "XAI_API_KEY",
    "SPAVN_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
];

/// Non-interactive environment defaults ported from OMP (`non-interactive-env.ts`).
/// Prevents pagers, credential prompts, interactive editors, and stdio buffering
/// from silently hanging unattended agent commands until timeout.
const NON_INTERACTIVE_ENV: &[(&str, &str)] = &[
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("MANPAGER", "cat"),
    ("SYSTEMD_PAGER", "cat"),
    ("BAT_PAGER", "cat"),
    ("DELTA_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("GLAB_PAGER", "cat"),
    ("PSQL_PAGER", "cat"),
    ("MYSQL_PAGER", "cat"),
    ("AWS_PAGER", ""),
    ("HOMEBREW_PAGER", "cat"),
    ("LESS", "FRX"),
    ("TERM", "dumb"),
    ("NO_COLOR", "1"),
    ("PYTHONUNBUFFERED", "1"),
    ("PYTHONUTF8", "1"),
    ("PYTHONIOENCODING", "utf-8"),
    ("GIT_EDITOR", "true"),
    ("VISUAL", "true"),
    ("EDITOR", "true"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_SEQUENCE_EDITOR", "true"),
    ("GCM_INTERACTIVE", "never"),
    ("SSH_ASKPASS", "false"),
    ("AGENT", "1"),
    ("npm_config_yes", "true"),
    ("npm_config_update_notifier", "false"),
    ("npm_config_fund", "false"),
    ("npm_config_audit", "false"),
    ("npm_config_progress", "false"),
    ("PNPM_DISABLE_SELF_UPDATE_CHECK", "true"),
    ("PNPM_UPDATE_NOTIFIER", "false"),
    ("YARN_ENABLE_TELEMETRY", "0"),
    ("YARN_ENABLE_PROGRESS_BARS", "0"),
    ("CARGO_TERM_PROGRESS_WHEN", "never"),
    ("DEBIAN_FRONTEND", "noninteractive"),
    ("PIP_NO_INPUT", "1"),
    ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
    ("TF_INPUT", "0"),
    ("TF_IN_AUTOMATION", "1"),
    ("GH_PROMPT_DISABLED", "1"),
    ("COMPOSER_NO_INTERACTION", "1"),
    ("CLOUDSDK_CORE_DISABLE_PROMPTS", "1"),
];

pub(crate) fn apply_non_interactive_env(cmd: &mut Command) {
    for (key, val) in NON_INTERACTIVE_ENV {
        cmd.env(key, val);
    }
    if std::env::var("SPAVN_BASH_NO_CI").ok().as_deref() != Some("1") {
        cmd.env("CI", "true");
    }
}

pub(crate) fn format_timeout_notice(sec_label: u64, output_is_empty: bool) -> String {
    if output_is_empty {
        format!(
            "[SPAVN Timeout: Command exceeded {}s limit, terminated automatically]\n[SPAVN Timeout Hint: 0 bytes of output were captured before timeout — likely stdout buffering, waiting on stdin/lock, or an unbounded batch. Narrow scope (single item / --limit) and enable unbuffered/live logging before retrying.]",
            sec_label
        )
    } else {
        format!(
            "[SPAVN Timeout: Command exceeded {}s limit, terminated automatically]",
            sec_label
        )
    }
}

pub(crate) fn apply_sandbox_env(cmd: &mut Command) {
    for key in SANDBOX_SCRUBBED_ENV_KEYS {
        cmd.env_remove(key);
    }
}

/// Builds a macOS Seatbelt (`sandbox-exec`) profile restricting writes to the workspace and
/// temp directories; with `strict_secret_deny` (`--sandbox`) it also denies reading the
/// [`SANDBOX_HIDDEN_HOME`] secret locations.
fn escape_sbpl_string(path: &Path) -> String {
    let mut out = String::new();
    for ch in path.to_string_lossy().chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' | '\0' => {}
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn build_macos_sandbox_profile(
    workspace_root: &Path,
    strict_secret_deny: bool,
) -> String {
    let ws = escape_sbpl_string(workspace_root);
    let mut profile = format!(
        "(version 1)(allow default)(deny file-write* (subpath \"/\"))(allow file-write* (subpath \"{}\") (subpath \"/tmp\") (subpath \"/private/tmp\") (subpath \"/var/folders\") (subpath \"/private/var/folders\") (literal \"/dev/null\"))",
        ws
    );
    if strict_secret_deny {
        let home = home_dir();
        profile.push_str("(deny file-read*");
        for rel in SANDBOX_HIDDEN_HOME {
            let p = escape_sbpl_string(&home.join(rel)).replace("\\\\", "/");
            profile.push_str(&format!(" (subpath \"{}\")", p));
        }
        profile.push(')');
    }
    profile
}

/// Wraps `program args…` in the OS sandbox `--sandbox` promises: writes confined to the
/// workspace and temp dirs, host secret paths unreadable. Fails closed: if no sandbox runtime
/// exists the command is refused rather than silently run unconfined.
pub(crate) fn sandboxed_command(
    workspace_root: &Path,
    program: &str,
    args: &[&str],
) -> Result<Command, String> {
    if cfg!(target_os = "macos") && Path::new("/usr/bin/sandbox-exec").exists() {
        let profile = build_macos_sandbox_profile(workspace_root, true);
        let mut c = Command::new("/usr/bin/sandbox-exec");
        c.args(["-p", &profile, program]).args(args);
        return Ok(c);
    }
    if cfg!(target_os = "linux") {
        if let Some(bwrap) = ["/usr/bin/bwrap", "/bin/bwrap"]
            .into_iter()
            .find(|p| Path::new(p).exists())
        {
            let ws = workspace_root.to_string_lossy().to_string();
            let mut c = Command::new(bwrap);
            c.args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"]);
            c.args(["--bind", &ws, &ws, "--bind", "/tmp", "/tmp"]);
            let home = home_dir();
            for rel in SANDBOX_HIDDEN_HOME {
                let p = home.join(rel);
                if p.is_dir() {
                    c.arg("--tmpfs").arg(&p);
                } else if p.exists() {
                    c.arg("--ro-bind").arg("/dev/null").arg(&p);
                }
            }
            c.arg("--chdir").arg(&ws).arg("--").arg(program).args(args);
            return Ok(c);
        }
    }
    #[cfg(windows)]
    {
        super::win_sandbox::build_sandbox_wrapper_command(workspace_root, program, args)
    }
    #[cfg(not(windows))]
    Err("BLOCKED by --sandbox: no sandbox runtime found (macOS needs /usr/bin/sandbox-exec, Linux needs bubblewrap `bwrap`). Refusing to run unconfined.".to_string())
}

/// Home-relative secret locations hidden from sandboxed commands on both platforms.
const SANDBOX_HIDDEN_HOME: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".netrc",
    ".docker/config.json",
    ".spavn/secrets.env",
    ".spavn/audit.key",
];

/// Injects `-timeout <default_timeout_sec>s` into any `go test` shell segment that does
/// not already specify `-timeout` / `--timeout` / `-test.timeout`. Never alters quoted
/// strings (e.g. `git commit -m "go test"`). This ensures deadlocked Go tests dump
/// goroutine stacks before the outer bash timeout kills the process.
pub(crate) fn inject_go_test_default_timeout(cmd: &str, default_timeout_sec: u64) -> String {
    if !cmd.contains("go") || !cmd.contains("test") || default_timeout_sec == 0 {
        return cmd.to_string();
    }
    let bytes = cmd.as_bytes();
    let mut out = String::with_capacity(cmd.len() + 24);
    let mut seg_start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if b == b'\\' && !in_single {
            escaped = true;
            i += 1;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            let sep_len = if b == b';' || b == b'\n' {
                1
            } else if i + 1 < bytes.len()
                && ((b == b'&' && bytes[i + 1] == b'&') || (b == b'|' && bytes[i + 1] == b'|'))
            {
                2
            } else {
                0
            };
            if sep_len > 0 {
                out.push_str(&rewrite_go_test_segment(
                    &cmd[seg_start..i],
                    default_timeout_sec,
                ));
                out.push_str(&cmd[i..i + sep_len]);
                i += sep_len;
                seg_start = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&rewrite_go_test_segment(
        &cmd[seg_start..],
        default_timeout_sec,
    ));
    out
}

fn rewrite_go_test_segment(seg: &str, default_timeout_sec: u64) -> String {
    // Tokenize with byte offsets (unquoted tokens only for command matching).
    let bytes = seg.as_bytes();
    let mut tokens: Vec<(usize, usize, &str)> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut in_s = false;
        let mut in_d = false;
        let mut esc = false;
        while i < bytes.len() {
            let b = bytes[i];
            if esc {
                esc = false;
                i += 1;
                continue;
            }
            if b == b'\\' && !in_s {
                esc = true;
                i += 1;
                continue;
            }
            if b == b'\'' && !in_d {
                in_s = !in_s;
                i += 1;
                continue;
            }
            if b == b'"' && !in_s {
                in_d = !in_d;
                i += 1;
                continue;
            }
            if !in_s && !in_d && b.is_ascii_whitespace() {
                break;
            }
            i += 1;
        }
        tokens.push((start, i, &seg[start..i]));
    }
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = tokens[idx].2;
        if tok == "env" || tok == "nohup" || tok == "time" {
            idx += 1;
            continue;
        }
        // Skip leading VAR=VALUE assignments
        if let Some(eq) = tok.find('=') {
            let key = &tok[..eq];
            if !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                idx += 1;
                continue;
            }
        }
        break;
    }
    if idx + 1 >= tokens.len() {
        return seg.to_string();
    }
    let bin = tokens[idx].2;
    let sub = tokens[idx + 1].2;
    let is_go_bin = bin == "go" || bin.ends_with("/go");
    if !is_go_bin || sub != "test" {
        return seg.to_string();
    }
    let has_timeout = tokens[idx + 2..].iter().any(|(_, _, t)| {
        *t == "-timeout"
            || *t == "--timeout"
            || t.starts_with("-timeout=")
            || t.starts_with("--timeout=")
            || *t == "-test.timeout"
            || t.starts_with("-test.timeout=")
    });
    if has_timeout {
        return seg.to_string();
    }
    let insert_at = tokens[idx + 1].1;
    let mut res = String::with_capacity(seg.len() + 18);
    res.push_str(&seg[..insert_at]);
    res.push_str(&format!(" -timeout {default_timeout_sec}s"));
    res.push_str(&seg[insert_at..]);
    res
}

#[cfg(test)]
mod security_tests {
    use super::*;

    #[test]
    fn extra_path_dirs_use_the_platform_separator_and_skip_duplicates() {
        let base = std::env::temp_dir().join(format!("spavn-path-{}", std::process::id()));
        let (new, known) = (base.join("new"), base.join("known"));
        fs::create_dir_all(&new).unwrap();
        fs::create_dir_all(&known).unwrap();
        let cur = std::env::join_paths([&known]).unwrap();
        let extra = [new.clone(), known.clone(), base.join("missing")];
        let joined = path_with_extra_dirs(&extra, &cur).unwrap();
        let parts: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(parts, vec![new, known.clone()]);
        assert!(path_with_extra_dirs(&[known], &cur).is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn macos_sandbox_profile_escapes_backslashes_and_quotes() {
        let evil = Path::new(r#"/tmp/ws\"(allow file-write* (subpath "/"))"#);
        let profile = build_macos_sandbox_profile(evil, false);
        assert!(
            profile.contains(r#"(subpath "/tmp/ws\\\"(allow file-write* (subpath \"/\"))")"#),
            "escaped path missing from SBPL profile: {profile}"
        );
    }

    #[test]
    fn check_egress_gate_fails_closed_on_unparseable_url() {
        let mut ctx = ToolContext::new(
            AccessMode::Auto,
            "local".to_string(),
            std::env::temp_dir(),
            crate::spavn_engine::AgentPhase::Code,
        );
        let res = check_egress_gate(&mut ctx, "http:///missing-host", false);
        assert!(
            res.as_deref()
                .is_some_and(|m| m.contains("BLOCKED by SPAVN Egress Policy")),
            "unparseable URL must fail closed, got: {res:?}"
        );
    }

    #[test]
    fn go_test_timeout_injected_safely_without_touching_quotes_or_explicit_flags() {
        assert_eq!(
            inject_go_test_default_timeout("go test -v -race ./...", 90),
            "go test -timeout 90s -v -race ./..."
        );
        assert_eq!(
            inject_go_test_default_timeout(
                "cd repo && CGO_ENABLED=1 go test -v ./... && go build .",
                120
            ),
            "cd repo && CGO_ENABLED=1 go test -timeout 120s -v ./... && go build ."
        );
        assert_eq!(
            inject_go_test_default_timeout("go test -timeout 5m ./...", 90),
            "go test -timeout 5m ./..."
        );
        assert_eq!(
            inject_go_test_default_timeout("go test --timeout=30s ./...", 90),
            "go test --timeout=30s ./..."
        );
        assert_eq!(
            inject_go_test_default_timeout(r#"git commit -m "fix go test ./..." && echo ok"#, 90),
            r#"git commit -m "fix go test ./..." && echo ok"#
        );
    }
}

#[cfg(all(test, unix))]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn a_background_process_holding_the_pipe_does_not_hang_bash() {
        let command = "sleep 20 & echo ready";
        let mut cmd = Command::new("bash");
        cmd.args(["-c", command]);
        let started = Instant::now();
        let outcome = run_bash_with_omp_lifecycle(cmd, command, 1, Some(60), None, None).unwrap();
        let BashLifecycleOutcome::Completed { code, stdout, .. } = outcome else {
            panic!("the command must complete, not be promoted");
        };
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8_lossy(&stdout), "ready\n");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }
}
