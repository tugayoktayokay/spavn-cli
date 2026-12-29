//! `spavn mcp` — minimal stdio MCP server (JSON-RPC 2.0, newline-delimited).
//!
//! Exposes spavn as a native tool for orchestrators (Hermes, Claude Code, Cursor …).
//! Each `spavn_run` call spawns this same binary headless (`-q -j`) in the requested
//! directory, so runs are process-isolated and crash-safe; the child's JSON result is
//! returned verbatim as the tool result.

use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const SERVER_NAME: &str = "spavn";
const DEFAULT_PROTOCOL: &str = "2024-11-05";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

fn tool_schema() -> Value {
    json!({
        "name": "spavn_run",
        "description": "Delegate a coding task to spavn (native Rust coding agent with LSP diagnostics, atomic edits and a structural test-verification gate). Returns spavn's JSON result: status, reply, files_changed, cost_usd and, with worktree=true, the isolated patch.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "Self-contained task including the exact verification command."},
                "cwd": {"type": "string", "description": "Absolute project directory to run in (on `host` when set; `~/...` allowed there)."},
                "host": {"type": "string", "description": "Optional SSH host/alias (e.g. m2, m3, user@host). The run executes on that machine over `ssh -o BatchMode=yes`, so the repo never leaves it. Omit for local."},
                "remote_bin": {"type": "string", "description": "spavn path on the remote host (default ~/.local/bin/spavn)."},
                "model": {"type": "string", "description": "Model key (default: spavn's configured default)."},
                "access": {"type": "string", "enum": ["safe", "auto", "sovereign"], "description": "Access mode (default auto)."},
                "phase": {"type": "string", "enum": ["plan", "code"], "description": "plan = read-only review, code = edits (default)."},
                "sandbox": {"type": "boolean", "description": "Run shell commands in the OS sandbox (default true)."},
                "worktree": {"type": "boolean", "description": "Work in an isolated git worktree and return a patch (default false)."},
                "apply": {"type": "boolean", "description": "With worktree: apply the patch back to the repo when the run succeeds."},
                "max_cost": {"type": "number", "description": "Hard USD spend cap for the run."},
                "session": {"type": "string", "description": "Resume a previous spavn session (path or id) for a follow-up pass."}
            },
            "required": ["prompt", "cwd"]
        }
    })
}

/// Builds the headless argv for one `spavn_run` call. Pure, unit-tested.
pub fn build_run_args(args: &Value) -> Result<(Vec<String>, String), String> {
    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("missing 'prompt'")?;
    let cwd = args
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("missing 'cwd'")?;
    let remote = remote_host(args)?.is_some();
    if !remote && !std::path::Path::new(cwd).is_dir() {
        return Err(format!("cwd is not a directory: {cwd}"));
    }
    let mut argv: Vec<String> = vec!["-q".into(), "-j".into()];
    let access = args.get("access").and_then(Value::as_str).unwrap_or("auto");
    if !matches!(access, "safe" | "auto" | "sovereign") {
        return Err(format!("invalid access: {access}"));
    }
    argv.extend(["-a".into(), access.into()]);
    if let Some(phase) = args.get("phase").and_then(Value::as_str) {
        if !matches!(phase, "plan" | "code") {
            return Err(format!("invalid phase: {phase}"));
        }
        argv.extend(["-P".into(), phase.into()]);
    }
    if let Some(model) = args.get("model").and_then(Value::as_str) {
        if !model.trim().is_empty() {
            argv.extend(["-m".into(), model.trim().into()]);
        }
    }
    if args.get("sandbox").and_then(Value::as_bool).unwrap_or(true) {
        argv.push("--sandbox".into());
    }
    if args
        .get("worktree")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        argv.push("--worktree".into());
        if args.get("apply").and_then(Value::as_bool).unwrap_or(false) {
            argv.push("--apply".into());
        }
    }
    if let Some(cost) = args.get("max_cost").and_then(Value::as_f64) {
        if cost.is_finite() && cost > 0.0 {
            argv.extend(["--max-cost".into(), format!("{cost}")]);
        }
    }
    if let Some(session) = args.get("session").and_then(Value::as_str) {
        if !session.trim().is_empty() {
            argv.extend(["-s".into(), session.trim().into()]);
        }
    }
    // `--` is not parsed by spavn; pass the prompt via -p so a leading '-' stays a prompt.
    argv.extend(["-p".into(), prompt.into()]);
    Ok((argv, cwd.to_string()))
}

/// Validated `host` argument. Only plain SSH destinations are accepted (no leading `-`, no
/// whitespace or shell metacharacters), so it can never be parsed as an ssh option.
pub fn remote_host(args: &Value) -> Result<Option<String>, String> {
    let Some(h) = args.get("host").and_then(Value::as_str).map(str::trim) else {
        return Ok(None);
    };
    if h.is_empty() || matches!(h, "local" | "localhost") {
        return Ok(None);
    }
    let ok = !h.starts_with('-')
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '@'));
    if ok {
        Ok(Some(h.to_string()))
    } else {
        Err(format!("invalid host: {h}"))
    }
}

/// POSIX single-quote one word for the remote shell.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Quote a path but keep a leading `~/` expandable by the remote shell.
fn sh_path(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) if !rest.is_empty() => format!("~/{}", sh_quote(rest)),
        _ if p == "~" => "~".to_string(),
        _ => sh_quote(p),
    }
}

/// Full `ssh` argv for running spavn on `host` inside `cwd`. Pure, unit-tested.
pub fn build_remote_command(
    host: &str,
    cwd: &str,
    remote_bin: &str,
    argv: &[String],
) -> Vec<String> {
    let mut script = format!(
        "cd {} && SPAVN_UPDATE_CHECK=0 exec {}",
        sh_path(cwd),
        sh_path(remote_bin)
    );
    for a in argv {
        script.push(' ');
        script.push_str(&sh_quote(a));
    }
    vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=15".into(),
        "-o".into(),
        "ServerAliveInterval=30".into(),
        host.into(),
        "--".into(),
        script,
    ]
}

/// Path of the spavn binary to spawn for each run.
///
/// A long-lived MCP server outlives binary upgrades: after `install`/`spavn update` replaces
/// the file, Linux reports `current_exe()` as `"<path> (deleted)"`, which no longer exists.
/// Strip that marker and run the binary now installed at the same path (the upgraded one).
pub fn resolve_self_exe() -> std::io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(strip_deleted_marker(&exe))
}

fn strip_deleted_marker(exe: &std::path::Path) -> std::path::PathBuf {
    let s = exe.to_string_lossy();
    match s.strip_suffix(" (deleted)") {
        Some(orig) => std::path::PathBuf::from(orig),
        None => exe.to_path_buf(),
    }
}

/// Extracts optional MCP `params._meta.progressToken` (string or number).
pub fn extract_progress_token(msg: &Value) -> Option<Value> {
    msg.pointer("/params/_meta/progressToken")
        .filter(|v| v.is_string() || v.is_number())
        .cloned()
}

/// Parses a structured headless progress line emitted on stderr by `spavn -q`.
pub fn parse_progress_line(line: &str) -> Option<&str> {
    line.trim()
        .strip_prefix("[spavn:progress]")
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Builds a standard MCP `notifications/progress` JSON-RPC 2.0 notification.
pub fn build_progress_notification(token: &Value, progress: u64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {
            "progressToken": token,
            "progress": progress,
            "message": message
        }
    })
}

fn run_spavn(args: &Value, emit_progress: &mut dyn FnMut(u64, &str)) -> (String, bool) {
    let (argv, cwd) = match build_run_args(args) {
        Ok(v) => v,
        Err(e) => return (format!("spavn_run error: {e}"), true),
    };
    let host = match remote_host(args) {
        Ok(h) => h,
        Err(e) => return (format!("spavn_run error: {e}"), true),
    };
    let mut cmd = if let Some(host) = host {
        let bin = args
            .get("remote_bin")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("~/.local/bin/spavn");
        let mut c = Command::new("ssh");
        c.args(build_remote_command(&host, &cwd, bin, &argv));
        c
    } else {
        let exe = match resolve_self_exe() {
            Ok(p) => p,
            Err(e) => return (format!("spavn_run error: cannot locate binary: {e}"), true),
        };
        let mut c = Command::new(exe);
        c.args(&argv)
            .current_dir(&cwd)
            .env("SPAVN_UPDATE_CHECK", "0");
        c
    };
    crate::tools::drop_inherited_fds(&mut cmd);
    let mut child = match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return (format!("spavn_run error: spawn failed: {e}"), true),
    };

    let stdout_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = out.read_to_string(&mut buf);
            buf
        })
    });
    let (tx, rx) = mpsc::channel::<String>();
    let stderr_handle = child.stderr.take().map(|err| {
        std::thread::spawn(move || {
            let reader = std::io::BufReader::new(err);
            for line in reader.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        })
    });

    let started = Instant::now();
    let mut progress_seq: u64 = 0;
    let mut last_progress = String::from("starting");
    let mut stderr_tail = String::new();
    loop {
        match rx.recv_timeout(HEARTBEAT_INTERVAL) {
            Ok(line) => {
                if let Some(msg) = parse_progress_line(&line) {
                    progress_seq += 1;
                    last_progress = msg.to_string();
                    emit_progress(progress_seq, msg);
                    let _ = writeln!(std::io::stderr(), "[spavn-mcp] {msg}");
                } else {
                    if stderr_tail.len() < 8000 {
                        if !stderr_tail.is_empty() {
                            stderr_tail.push('\n');
                        }
                        stderr_tail.push_str(&line);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                progress_seq += 1;
                let hb = format!(
                    "heartbeat elapsed={}s last={}",
                    started.elapsed().as_secs(),
                    last_progress
                );
                emit_progress(progress_seq, &hb);
                let _ = writeln!(std::io::stderr(), "[spavn-mcp] {hb}");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if let Some(h) = stderr_handle {
        let _ = h.join();
    }
    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default()
        .trim()
        .to_string();
    let status = match child.wait() {
        Ok(s) => s,
        Err(e) => return (format!("spavn_run error: wait failed: {e}"), true),
    };
    if stdout.is_empty() {
        (
            format!(
                "spavn exited with {} and no output. {}",
                status,
                stderr_tail.chars().take(4000).collect::<String>()
            ),
            true,
        )
    } else {
        (stdout, !status.success())
    }
}

/// Handles one JSON-RPC message. Returns `None` for notifications.
pub fn handle_message(msg: &Value) -> Option<Value> {
    handle_message_with_progress(msg, &mut |_| {})
}

/// Handles one JSON-RPC message, emitting any `notifications/progress` messages via `notify`.
pub fn handle_message_with_progress<F: FnMut(Value)>(msg: &Value, notify: &mut F) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let id = id?; // notifications (no id) never get a response
    let result = match method {
        "initialize" => {
            let proto = msg
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL);
            json!({
                "protocolVersion": proto,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")}
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": [tool_schema()]}),
        "tools/call" => {
            let name = msg
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            if name != "spavn_run" {
                return Some(json!({
                    "jsonrpc": "2.0", "id": id,
                    "error": {"code": -32602, "message": format!("unknown tool: {name}")}
                }));
            }
            let args = msg
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let token = extract_progress_token(msg);
            let mut emit = |seq: u64, text: &str| {
                if let Some(tok) = token.as_ref() {
                    notify(build_progress_notification(tok, seq, text));
                }
            };
            let (text, is_error) = run_spavn(&args, &mut emit);
            json!({"content": [{"type": "text", "text": text}], "isError": is_error})
        }
        _ => {
            return Some(json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("method not found: {method}")}
            }));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// Blocking stdio loop. Returns when stdin closes.
pub fn run() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut write_failed = false;
        let reply = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => handle_message_with_progress(&msg, &mut |notif| {
                if !write_failed
                    && writeln!(stdout, "{notif}")
                        .and_then(|_| stdout.flush())
                        .is_err()
                {
                    write_failed = true;
                }
            }),
            Err(e) => Some(json!({
                "jsonrpc": "2.0", "id": null,
                "error": {"code": -32700, "message": format!("parse error: {e}")}
            })),
        };
        if write_failed {
            break;
        }
        if let Some(r) = reply {
            if writeln!(stdout, "{r}")
                .and_then(|_| stdout.flush())
                .is_err()
            {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_host_validation_and_command() {
        assert_eq!(remote_host(&json!({})).unwrap(), None);
        assert_eq!(remote_host(&json!({"host": "local"})).unwrap(), None);
        assert_eq!(
            remote_host(&json!({"host": "m2"})).unwrap().as_deref(),
            Some("m2")
        );
        assert!(remote_host(&json!({"host": "-oProxyCommand=x"})).is_err());
        assert!(remote_host(&json!({"host": "m2; rm -rf /"})).is_err());
        // remote cwd is not checked locally
        let (argv, dir) = build_run_args(&json!({
            "prompt": "fix it's bug", "cwd": "~/apps/my repo", "host": "m2"
        }))
        .unwrap();
        let cmd = build_remote_command("m2", &dir, "~/.local/bin/spavn", &argv);
        assert_eq!(
            &cmd[..7],
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=15",
                "-o",
                "ServerAliveInterval=30",
                "m2"
            ]
        );
        assert_eq!(cmd[7], "--");
        let script = &cmd[8];
        assert!(script.starts_with(
            "cd ~/'apps/my repo' && SPAVN_UPDATE_CHECK=0 exec ~/'.local/bin/spavn' '-q' '-j'"
        ));
        assert!(script.ends_with("'-p' 'fix it'\\''s bug'"));
    }

    #[test]
    fn upgraded_binary_path_drops_deleted_marker() {
        let p = std::path::Path::new("/home/u/.local/bin/spavn (deleted)");
        assert_eq!(
            strip_deleted_marker(p),
            std::path::PathBuf::from("/home/u/.local/bin/spavn")
        );
        let q = std::path::Path::new("/usr/bin/spavn");
        assert_eq!(strip_deleted_marker(q), q.to_path_buf());
    }

    #[test]
    fn initialize_and_list() {
        let r = handle_message(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}})).unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["serverInfo"]["name"], "spavn");
        let l = handle_message(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        assert_eq!(l["result"]["tools"][0]["name"], "spavn_run");
    }

    #[test]
    fn notifications_get_no_reply_and_unknown_methods_error() {
        assert!(
            handle_message(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                .is_none()
        );
        let r = handle_message(&json!({"jsonrpc":"2.0","id":3,"method":"nope"})).unwrap();
        assert_eq!(r["error"]["code"], -32601);
        let t = handle_message(
            &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"other"}}),
        )
        .unwrap();
        assert_eq!(t["error"]["code"], -32602);
    }

    #[test]
    fn build_args_validates_and_maps_flags() {
        let tmp = std::env::temp_dir();
        let cwd = tmp.to_string_lossy().to_string();
        let (argv, dir) = build_run_args(&json!({
            "prompt": "-fix tests", "cwd": cwd, "model": "m1", "worktree": true,
            "apply": true, "max_cost": 0.5, "phase": "plan"
        }))
        .unwrap();
        assert_eq!(dir, cwd);
        let joined = argv.join(" ");
        assert!(joined.starts_with(
            "-q -j -a auto -P plan -m m1 --sandbox --worktree --apply --max-cost 0.5"
        ));
        assert_eq!(&argv[argv.len() - 2..], ["-p", "-fix tests"]);
        assert!(build_run_args(&json!({"prompt":"x"})).is_err());
        assert!(build_run_args(&json!({"prompt":"x","cwd":"/definitely/not/here"})).is_err());
        assert!(build_run_args(&json!({"prompt":"x","cwd":cwd,"access":"root"})).is_err());
        let (a2, _) = build_run_args(&json!({"prompt":"x","cwd":cwd,"sandbox":false})).unwrap();
        assert!(!a2.contains(&"--sandbox".to_string()));
    }

    #[test]
    fn progress_token_and_notifications_parse_cleanly() {
        let req = json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": "spavn_run", "_meta": {"progressToken": "tok-1"}, "arguments": {}}
        });
        let tok = extract_progress_token(&req).unwrap();
        assert_eq!(tok, json!("tok-1"));
        assert!(extract_progress_token(&json!({"params": {}})).is_none());
        assert_eq!(
            parse_progress_line("[spavn:progress] step=2 phase=tool bash cargo test"),
            Some("step=2 phase=tool bash cargo test")
        );
        assert_eq!(parse_progress_line("ordinary stderr warning"), None);
        let notif = build_progress_notification(&tok, 3, "step=2 phase=llm");
        assert_eq!(notif["method"], "notifications/progress");
        assert_eq!(notif["params"]["progressToken"], "tok-1");
        assert_eq!(notif["params"]["progress"], 3);
        assert_eq!(notif["params"]["message"], "step=2 phase=llm");
    }
}
