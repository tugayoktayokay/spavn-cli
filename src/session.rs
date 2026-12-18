use crate::ansi::{DIM, GREEN, RESET};
use crate::config::{spavn_dir, tr_en};
use crate::hud::{self, LiveSpinner};
use crate::router::{stream_chat_completion, ChatMessage, ModelEndpoint};
use crate::state::{list_live_tasks, LiveTaskStatus};
use std::fs;
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;

fn secure_file(path: &Path) {
    #[cfg(unix)]
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_FILE_MODE));
    #[cfg(not(unix))]
    let _ = path;
}

fn harden_sessions_dir(dir: &Path) {
    #[cfg(unix)]
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE));
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                secure_file(&path);
            }
        }
    }
}

static SESSIONS_HARDENED: std::sync::Once = std::sync::Once::new();

pub fn sessions_dir() -> PathBuf {
    let dir = spavn_dir().join("sessions");
    let _ = fs::create_dir_all(&dir);
    SESSIONS_HARDENED.call_once(|| harden_sessions_dir(&dir));
    dir
}

/// Sidecar path next to the active session (`session-X.<suffix>`), used for session-local
/// state that must not be mixed into the JSONL transcript (context notes, goal state).
pub fn session_sidecar_path(session: &Path, suffix: &str) -> PathBuf {
    let stem = session
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("session");
    session
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{stem}.{suffix}"))
}

/// Persistent experimental context notebook for the active session. OMP keeps this in the
/// session journal; spavn stores it as a small sidecar file next to the session JSONL.
pub fn session_context_notes_path(session: &Path) -> PathBuf {
    session_sidecar_path(session, "context-notes.md")
}

pub fn load_session_context_notes(session: &Path) -> Option<String> {
    let raw = fs::read_to_string(session_context_notes_path(session)).ok()?;
    let trimmed = raw.trim_end();
    if trimmed.trim().is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn save_session_context_notes(session: &Path, text: &str) -> Result<usize, String> {
    let bytes = text.len();
    if bytes > 16_384 {
        return Err(format!(
            "Context notes are {bytes} bytes; the limit is 16384 UTF-8 bytes."
        ));
    }
    let path = session_context_notes_path(session);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("context notes dir: {e}"))?;
    }
    fs::write(&path, text).map_err(|e| format!("context notes write: {e}"))?;
    secure_file(&path);
    Ok(bytes)
}

pub fn session_goal_path(session: &Path) -> PathBuf {
    session_sidecar_path(session, "goal.json")
}

pub fn new_session_path() -> PathBuf {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let ts = dur.as_secs();
    let dir = sessions_dir();
    let mut path = dir.join(format!("session-{}.jsonl", ts));
    // Atomically reserve the path so two processes starting in the same second
    // never share a file. `create_new` fails if the file already exists.
    // NOTE: `create_new` requires write (or append) access; without `.write(true)`
    // it always returns `Err(InvalidInput)` and the file is never created.
    if fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .is_err()
    {
        path = dir.join(format!("session-{}-{}.jsonl", ts, dur.subsec_millis()));
        let _ = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path);
    }
    secure_file(&path);
    path
}

pub fn latest_session_path() -> Option<PathBuf> {
    let dir = sessions_dir();
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    // Sort by mtime (not by name): the same-second collision case produces
    // `session-T.jsonl` (created first) and `session-T-<ms>.jsonl` (created second).
    // A lexicographic sort puts the base name (`.` = 0x2E) *after* the millis name
    // (`-` = 0x2D), so `pop()` would return the older base file. mtime is the true
    // "latest" and matches `list_recent_sessions` ordering.
    entries.sort_by(|a, b| {
        let ma = fs::metadata(a)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mb = fs::metadata(b)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        ma.cmp(&mb).then_with(|| a.cmp(b))
    });
    entries.pop()
}

pub fn load_session(path: &PathBuf) -> Vec<ChatMessage> {
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut messages = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        if let Ok(mut msg) = serde_json::from_str::<ChatMessage>(&line) {
            if !messages.is_empty() && msg.role == "system" {
                continue;
            }
            if msg.role == "assistant" && msg.tool_calls.is_none() {
                if let Some(ref c) = msg.content {
                    if c.contains("DSML") && c.contains("invoke") {
                        let recovered = crate::router::recover_inline_tool_calls(c);
                        if !recovered.is_empty() {
                            let stripped = crate::router::strip_recovered_tool_markup(c);
                            msg.content = if stripped.is_empty() {
                                None
                            } else {
                                Some(stripped)
                            };
                            msg.tool_calls = Some(recovered);
                        }
                    }
                }
            }
            messages.push(msg);
        }
    }
    messages
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub orphaned_tool_calls_repaired: usize,
    pub has_unfinished_turn: bool,
}

/// Repairs a session interrupted mid-turn (e.g. SIGKILL/crash):
/// - Any `assistant` message with `tool_calls` missing matching `tool` results gets synthetic
///   interruption `tool_result` entries right after its partial tool results so providers never
///   reject the resumed transcript with HTTP 400.
/// - Reports `has_unfinished_turn = true` when orphan tool calls were repaired or the transcript
///   ends on a `user`/`tool` message (process died while waiting for the model).
pub fn repair_interrupted_session(messages: &mut Vec<ChatMessage>) -> RestoreReport {
    let mut report = RestoreReport::default();
    let mut repaired: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    let mut i = 0;
    while i < messages.len() {
        let msg = messages[i].clone();
        if msg.role == "assistant" {
            if let Some(calls) = msg.tool_calls.as_ref().filter(|c| !c.is_empty()) {
                repaired.push(msg.clone());
                let mut j = i + 1;
                let mut answered: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                while j < messages.len() && messages[j].role == "tool" {
                    if let Some(id) = &messages[j].tool_call_id {
                        answered.insert(id.clone());
                    }
                    repaired.push(messages[j].clone());
                    j += 1;
                }
                for tc in calls {
                    if !answered.contains(&tc.id) {
                        repaired.push(ChatMessage::tool_result(
                            tc.id.clone(),
                            tc.function.name.clone(),
                            "[SPAVN RESTORE: process exited before this tool call completed. Re-check workspace state before retrying if needed.]".to_string(),
                        ));
                        report.orphaned_tool_calls_repaired += 1;
                    }
                }
                i = j;
                continue;
            }
        }
        repaired.push(msg);
        i += 1;
    }
    *messages = repaired;
    report.has_unfinished_turn = report.orphaned_tool_calls_repaired > 0
        || matches!(
            messages.last().map(|m| m.role.as_str()),
            Some("user") | Some("tool")
        );
    report
}

pub fn append_message(path: &PathBuf, msg: &ChatMessage) {
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        secure_file(path);
        if let Ok(line) = serde_json::to_string(msg) {
            let _ = writeln!(file, "{}", line);
        }
    }
}

static SESSION_REWRITE_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Atomically rewrites a session JSONL file via a sibling temporary file + `fs::rename`,
/// so a crash or full disk during `/compact` never leaves a truncated or zeroed session file.
pub fn rewrite_session(path: &PathBuf, messages: &[ChatMessage]) {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let _ = fs::create_dir_all(parent);
    let seq = SESSION_REWRITE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("session.jsonl");
    let tmp_path = parent.join(format!(".{}.{}.{}.tmp", fname, std::process::id(), seq));

    let write_res: std::io::Result<()> = (|| {
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        for msg in messages {
            if let Ok(line) = serde_json::to_string(msg) {
                writeln!(file, "{}", line)?;
            }
        }
        file.flush()?;
        Ok(())
    })();

    if write_res.is_ok() {
        secure_file(&tmp_path);
        if fs::rename(&tmp_path, path).is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
    } else {
        let _ = fs::remove_file(&tmp_path);
    }
}

pub fn fork_session(messages: &[ChatMessage]) -> PathBuf {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let ts = dur.as_secs();
    // Include subsec_millis so two forks in the same second don't collide:
    // `rewrite_session` truncates, so a same-second fork would clobber the first.
    let forked_path =
        sessions_dir().join(format!("session-{}-{}-fork.jsonl", ts, dur.subsec_millis()));
    rewrite_session(&forked_path, messages);
    forked_path
}

/// Sidecar next to `session-X.jsonl` holding the model key chosen inside that session, so a
/// `/model` switch stays scoped to its own session instead of leaking into every new terminal.
fn session_model_path(session: &Path) -> PathBuf {
    session.with_extension("model")
}

pub fn save_session_model(session: &Path, model_key: &str) {
    let key = model_key.trim();
    if key.is_empty() {
        return;
    }
    let path = session_model_path(session);
    if crate::config::write_atomic(&path, &format!("{}\n", key)).is_ok() {
        secure_file(&path);
    }
    // Only real sessions seed the cross-terminal default (scratch/test paths must not).
    if session.starts_with(sessions_dir()) {
        crate::config::save_last_model(key);
    }
}

pub fn load_session_model(session: &Path) -> Option<String> {
    let raw = fs::read_to_string(session_model_path(session)).ok()?;
    let key = raw.trim();
    (!key.is_empty()).then(|| key.to_string())
}

/// `session-X.models` — append-only history of every model that served a step in this session
/// (`<unix-secs>\t<model>` per switch). The `.model` sidecar only keeps the *latest* key, so a
/// session that ran half on one model and half on another looked single-model in every review.
fn session_models_log_path(session: &Path) -> PathBuf {
    session.with_extension("models")
}

/// Records `model_key` as the model serving the next step, but only when it differs from the
/// last recorded one, so the log is a list of switches rather than one line per step.
pub fn record_session_model_use(session: &Path, model_key: &str) {
    let key = model_key.trim();
    if key.is_empty() {
        return;
    }
    if load_session_model_history(session)
        .last()
        .is_some_and(|(_, last)| last == key)
    {
        return;
    }
    let path = session_models_log_path(session);
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        secure_file(&path);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = f.write_all(format!("{}\t{}\n", ts, key).as_bytes());
    }
}

/// `(unix_secs, model_key)` switches in chronological order; empty for sessions predating the log.
pub fn load_session_model_history(session: &Path) -> Vec<(u64, String)> {
    let Ok(raw) = fs::read_to_string(session_models_log_path(session)) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|l| {
            let (ts, key) = l.split_once('\t')?;
            let key = key.trim();
            (!key.is_empty()).then(|| (ts.trim().parse().unwrap_or(0), key.to_string()))
        })
        .collect()
}

/// Copies the full session to `session-X.pre-compact-<n>.jsonl.bak` before compaction rewrites
/// it in place. Compaction is lossy by design, and without this the agent could not verify its
/// own earlier actions — it searched the pruned file, found nothing, and denied having done them.
/// The `.bak` extension keeps the archive out of session listings and `latest_session_path`.
pub fn archive_session_before_compact(session: &Path) -> Option<PathBuf> {
    let meta = fs::metadata(session).ok()?;
    if meta.len() == 0 {
        return None;
    }
    let stem = session.file_stem()?.to_str()?;
    let parent = session.parent()?;
    let mut n = 1usize;
    let target = loop {
        let candidate = parent.join(format!("{}.pre-compact-{}.jsonl.bak", stem, n));
        if !candidate.exists() {
            break candidate;
        }
        n += 1;
    };
    fs::copy(session, &target).ok()?;
    secure_file(&target);
    Some(target)
}

#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub path: PathBuf,
    pub filename: String,
    pub age_label: String,
    pub message_count: usize,
    pub preview: String,
}

fn clean_user_preview(raw: &str) -> String {
    let cleaned = strip_spavn_internal_blocks(raw);
    let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(42).collect();
    if chars.next().is_some() {
        format!("{}…", head)
    } else {
        head
    }
}

fn format_relative_age(now_secs: u64, mtime_secs: u64) -> String {
    let diff = now_secs.saturating_sub(mtime_secs);
    if diff < 60 {
        format!("{}{}", diff.max(1), tr_en("sn önce", "s ago").to_owned())
    } else if diff < 3600 {
        format!("{}{}", diff / 60, tr_en("dk önce", "m ago").to_owned())
    } else if diff < 86400 {
        let hrs = (diff / 3600).to_string();
        let mins = ((diff % 3600) / 60).to_string();
        tr_en("{0}sa {1}dk önce", "{0}h {1}m ago")
            .replace("{0}", &hrs)
            .replace("{1}", &mins)
            .to_string()
    } else {
        format!("{}{}", diff / 86400, tr_en("gün önce", "d ago").to_owned())
    }
}

pub fn list_recent_sessions(limit: usize) -> Vec<SessionSummary> {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    if let Ok(rd) = fs::read_dir(sessions_dir()) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                files.push((p, mtime));
            }
        }
    }

    files.sort_by_key(|a| std::cmp::Reverse(a.1));

    let mut summaries = Vec::new();
    for (path, mtime_secs) in files.into_iter().take(limit) {
        let msgs = load_session(&path);
        let mut msg_count = 0usize;
        let mut first_user = String::new();
        let mut last_user = String::new();
        for m in &msgs {
            if m.role == "user" || m.role == "assistant" {
                msg_count += 1;
            }
            if m.role == "user" {
                if let Some(ref c) = m.content {
                    let cleaned = clean_user_preview(c);
                    if !cleaned.is_empty() {
                        if first_user.is_empty() {
                            first_user = cleaned.clone();
                        }
                        last_user = cleaned;
                    }
                }
            }
        }
        let preview = if !last_user.is_empty() {
            last_user
        } else if !first_user.is_empty() {
            first_user
        } else {
            tr_en("(Boş oturum)", "(Empty session)").to_owned()
        };
        let filename = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let age_label = format_relative_age(now_secs, mtime_secs);
        summaries.push(SessionSummary {
            path,
            filename,
            age_label,
            message_count: msg_count,
            preview,
        });
    }
    summaries
}

/// Headroom for the tool-card header summary (`╭─ ⚡ bash [local] …`).
pub const SUMMARY_MAX_CHARS: usize = 80;

/// Squeezes one summary into a single display line.
///
/// Heredocs, `&&` chains and multi-line regexes all reach us as one argument string, so a
/// raw newline would render a second physical row while the card header believes it printed
/// one — the inline dock then erases with the wrong row count and eats the lines above it
/// (`cd … <<'EOF'` cards appeared as a bare `cd` followed by an empty header). Whitespace
/// runs collapse to one space, ANSI sequences drop out (shared `ansi::skip_escape`) and control
/// bytes are whitespace, so an argument can never repaint or wrap the header.
///
/// Overlong text keeps both ends and loses its middle: `cd <path> && <real command>` is the
/// common shape, so cutting the tail turned the header into a bare `cd` — the command is the
/// half a reader needs.
pub fn one_line(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars * 2));
    let mut gap = false;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            crate::ansi::skip_escape(&mut chars);
            continue;
        }
        if ch.is_whitespace() || ch.is_control() {
            gap = !out.is_empty();
            continue;
        }
        if gap {
            out.push(' ');
            gap = false;
        }
        out.push(ch);
    }
    if out.chars().count() <= max_chars {
        return out;
    }
    let (cut, _) = crate::ansi::truncate_ansi_to_width_middle(&out, max_chars);
    cut.trim_end_matches(crate::ansi::RESET).to_string()
}

/// Mirrors the executor's argument aliases exactly.
///
/// The header used to read only the canonical key while `execute_tool` accepts aliases, so a
/// call spelled `{"cmd": …}`, `{"file_path": …}` or `{"target": "host", …}` rendered an empty
/// or lying header (`╭─ ⚡ bash [local]` with no command, or `[local]` for a remote run).
/// The alias table lives in `tools::get_str_alias`, so both sides now agree by construction.
pub fn summarize_tool_args(name: &str, args_json: &str, default_host: &str) -> String {
    use crate::tools::get_str_alias;

    let Ok(val) = serde_json::from_str::<serde_json::Value>(args_json) else {
        return String::new();
    };
    let raw = match name {
        "read" | "edit" | "write" | "read_file" | "edit_file" | "write_file" => {
            get_str_alias(&val, &["path", "file_path", "file", "filepath"]).to_string()
        }
        // Heredoc bodies and multi-line scripts arrive as a single argument, but only the first
        // physical line names what the call does. Keeping the body let it swallow the whole
        // header, so the leading `cd <path>` — the part the reader actually needs — got cut.
        "bash" => {
            let op = get_str_alias(&val, &["op", "action"]);
            let job_id = get_str_alias(&val, &["job_id", "job", "id", "pid"]);
            if matches!(op, "status" | "list" | "kill") {
                if job_id.is_empty() {
                    format!("[job:{}]", op)
                } else {
                    format!("[job:{}] {}", op, job_id)
                }
            } else {
                let explicit_host = get_str_alias(&val, &["host", "target"]);
                let host = if explicit_host.is_empty() {
                    default_host
                } else {
                    explicit_host
                };
                let command = get_str_alias(&val, &["command", "cmd", "script", "shell"]);
                let mut lines = command.lines();
                let first_line = lines.next().unwrap_or("");
                let trimmed_first = first_line.trim_end();
                let summary_cmd = if trimmed_first.ends_with(" -c '")
                    || trimmed_first.ends_with(" -c \"")
                    || trimmed_first.ends_with(" -e '")
                    || trimmed_first.ends_with(" -e \"")
                {
                    if let Some(next_non_empty) = lines.map(str::trim).find(|l| !l.is_empty()) {
                        let quote = trimmed_first.chars().last().unwrap_or('\'');
                        format!("{}{} …{}", trimmed_first, next_non_empty, quote)
                    } else {
                        first_line.to_string()
                    }
                } else {
                    first_line.to_string()
                };
                format!("[{}] {}", host, summary_cmd)
            }
        }
        "search" => get_str_alias(&val, &["pattern", "query", "regex", "search"]).to_string(),
        "glob" | "find_files" | "list_files" | "file_glob" => {
            get_str_alias(&val, &["pattern", "glob", "query", "name", "match"]).to_string()
        }
        "memory" => {
            let op = get_str_alias(&val, &["op", "action", "mode"]);
            let op = if op.is_empty() { "recall" } else { op };
            format!(
                "{}: {}",
                op,
                get_str_alias(&val, &["query", "text", "content", "note"])
            )
        }
        "skill" => get_str_alias(&val, &["name", "skill", "id", "query"]).to_string(),
        "web" => {
            let url = get_str_alias(&val, &["url", "href", "link"]);
            if url.is_empty() {
                get_str_alias(&val, &["query", "q", "search"]).to_string()
            } else {
                url.to_string()
            }
        }
        "subagent" | "spawn_submodels" | "task" | "delegate" => {
            get_str_alias(&val, &["task", "prompt", "query", "objective"]).to_string()
        }
        _ => String::new(),
    };
    one_line(&raw, SUMMARY_MAX_CHARS)
}

/// What a call actually acts on, for matching against live task titles.
///
/// The header summary is a *display* string (`[local] cd ~/x && cargo test`), so deriving a
/// path stem from it produced nonsense and no task ever advanced from a shell step. This keeps
/// the display and the matcher on one alias table but two different outputs.
pub fn tool_progress_target(name: &str, args_json: &str) -> String {
    use crate::tools::get_str_alias;

    let Ok(val) = serde_json::from_str::<serde_json::Value>(args_json) else {
        return String::new();
    };
    match name {
        "read" | "edit" | "write" | "read_file" | "edit_file" | "write_file" => {
            get_str_alias(&val, &["path", "file_path", "file", "filepath"]).to_string()
        }
        "bash" => {
            let command = get_str_alias(&val, &["command", "cmd", "script", "shell"]);
            // `cd <dir> && <real command>` is the common shape; the leading segment names a
            // directory, so the actionable half is the last one.
            command
                .lines()
                .next()
                .unwrap_or("")
                .rsplit("&&")
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        }
        "search" => get_str_alias(&val, &["pattern", "query", "regex", "search"]).to_string(),
        _ => String::new(),
    }
}

pub fn safe_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if max_bytes >= s.len() {
        return s;
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    &s[..idx]
}

pub fn safe_utf8_suffix(s: &str, tail_bytes: usize) -> &str {
    if tail_bytes >= s.len() {
        return s;
    }
    let mut idx = s.len() - tail_bytes;
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    &s[idx..]
}

pub fn evict_old_skill_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<active_skill") {
        out.push_str(&rest[..start]);
        let after_start = &rest[start..];
        if let Some(end) = after_start.find("</active_skill>") {
            out.push_str(
                "[SPAVN Skill Evicted: 1-turn skill instructions auto-removed to save context]",
            );
            rest = &after_start[end + "</active_skill>".len()..];
        } else {
            out.push_str(after_start);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

pub fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    crate::hud::estimate_messages_tokens(messages)
}

pub const USER_MESSAGES_HEADER: &str =
    "[User Messages — verbatim, chronological; later messages override earlier ones]:";
pub const USER_MESSAGES_OVERRIDE_NOTE: &str =
    "(Later instructions supersede earlier conflicting ones, e.g. 'don't deploy' then 'deploy'. Latest instruction always wins.)";
pub const USER_MESSAGES_BUDGET: usize = 16_000;
pub const USER_MSG_SHORT_THRESHOLD: usize = 500;
pub const USER_MSG_HEAD_CHARS: usize = 400;
pub const USER_MSG_TRUNC_SUFFIX: &str = "… [kısaltıldı: tamamı oturum dosyasında]";
pub const KEEP_LAST_VERBATIM_COUNT: usize = 8;

/// Returns `true` for synthetic `role: "user"` messages injected by SPAVN itself
/// (verification gates, loop redirects, async completions, compaction handoffs, live steering).
pub fn is_internal_synthetic_user_message(raw: &str) -> bool {
    let s = raw.trim_start();
    s.starts_with("[SPAVN VERIFICATION GATE]")
        || s.starts_with("[SPAVN AUTO TEST RUN")
        || s.starts_with("[SPAVN VISUAL VERIFICATION]")
        || s.starts_with("[SPAVN Auto-Compact")
        || s.starts_with("[SPAVN Semantic Context Handoff")
        || s.starts_with("[SPAVN FOCUS GATE")
        || s.starts_with("[SPAVN ASYNC JOB COMPLETED")
        || s.starts_with("[SPAVN TOOL-CALL LOOP REDIRECT")
        || s.starts_with("[SPAVN INVESTIGATION BUDGET STOP]")
        || s.starts_with("[SPAVN TTSR RULE WARNING")
        || s.starts_with("[SPAVN LENGTH-STOP RECOVERY]")
        || s.starts_with("[SPAVN PHANTOM-EDIT RECOVERY]")
        || s.starts_with("[SPAVN UNEXPECTED-STOP")
        || s.starts_with("[Self-Correction")
        || s.starts_with("[LIVE USER STEERING")
}

fn find_xml_open_tag(haystack: &str, tag: &str) -> Option<usize> {
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(tag) {
        let pos = offset + rel;
        let after = pos + tag.len();
        if let Some(next_ch) = haystack[after..].chars().next() {
            if next_ch == '>' || next_ch.is_whitespace() {
                return Some(pos);
            }
        }
        offset = after;
    }
    None
}

pub fn strip_spavn_internal_blocks(raw: &str) -> String {
    let mut s = raw.to_string();
    let mut search_from = 0usize;
    while let Some(rel) = find_xml_open_tag(&s[search_from..], "<spavn_knowledge_artifacts") {
        let start = search_from + rel;
        if let Some(end) = s[start..].find("</spavn_knowledge_artifacts>") {
            let after_idx = start + end + "</spavn_knowledge_artifacts>".len();
            s = format!("{}{}", &s[..start], &s[after_idx..]);
            search_from = start;
        } else {
            // Never delete trailing user text if the user literally typed an unclosed tag name.
            search_from = start + "<spavn_knowledge_artifacts".len();
        }
    }
    let mut search_from = 0usize;
    while let Some(rel) = find_xml_open_tag(&s[search_from..], "<active_skill") {
        let start = search_from + rel;
        if let Some(end) = s[start..].find("</active_skill>") {
            let mut after_idx = start + end + "</active_skill>".len();
            let after_slice = &s[after_idx..];
            let trimmed_after = after_slice.trim_start();
            if trimmed_after.starts_with("(The above @") {
                if let Some(close_paren) = trimmed_after.find(')') {
                    let offset = after_slice.len() - trimmed_after.len();
                    after_idx += offset + close_paren + 1;
                }
            }
            s = format!("{}{}", &s[..start], &s[after_idx..]);
            search_from = start;
        } else {
            // Never delete trailing user text if the user literally typed an unclosed tag name.
            search_from = start + "<active_skill".len();
        }
    }
    let mut trimmed = s.trim();
    loop {
        if trimmed.starts_with("[SPAVN ROLE:")
            || trimmed.starts_with("[ROLE:")
            || trimmed.starts_with("[SPAVN PHASE:")
        {
            if let Some(nl) = trimmed.find('\n') {
                trimmed = trimmed[nl + 1..].trim();
                continue;
            } else {
                trimmed = "";
                break;
            }
        }
        if let Some(stripped) =
            trimmed.strip_prefix("[LIVE USER STEERING INSTRUCTION — Prioritize this immediately]: ")
        {
            trimmed = stripped.trim();
            continue;
        }
        break;
    }
    trimmed.to_string()
}

pub fn clean_user_message(raw: &str) -> Option<String> {
    let cleaned = strip_spavn_internal_blocks(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed.starts_with("[SPAVN ") {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn is_user_entry_header(line: &str) -> Option<(usize, &str)> {
    let rest = line.trim_start().strip_prefix('U')?;
    let digits_len = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let num = rest[..digits_len].parse::<usize>().ok()?;
    let after_num = &rest[digits_len..];
    if let Some(msg_start) = after_num.strip_prefix(':') {
        let trimmed_start = msg_start.strip_prefix(' ').unwrap_or(msg_start);
        Some((num, trimmed_start))
    } else {
        None
    }
}

pub fn format_user_messages_section(msgs: &[String]) -> String {
    if msgs.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str(USER_MESSAGES_HEADER);
    out.push('\n');
    out.push_str(USER_MESSAGES_OVERRIDE_NOTE);
    for (idx, msg) in msgs.iter().enumerate() {
        out.push('\n');
        out.push_str(&format!("U{}: {}", idx + 1, msg));
    }
    out
}

pub fn apply_user_messages_budget(msgs: &mut [String]) {
    let total_chars = format_user_messages_section(msgs).chars().count();
    if total_chars <= USER_MESSAGES_BUDGET {
        return;
    }
    let n = msgs.len();
    let candidate_end = n.saturating_sub(KEEP_LAST_VERBATIM_COUNT);
    for i in 0..candidate_end {
        if msgs[i].chars().count() > USER_MSG_SHORT_THRESHOLD
            && !msgs[i].ends_with(USER_MSG_TRUNC_SUFFIX)
        {
            let head: String = msgs[i].chars().take(USER_MSG_HEAD_CHARS).collect();
            msgs[i] = format!("{}{}", head, USER_MSG_TRUNC_SUFFIX);
            if format_user_messages_section(msgs).chars().count() <= USER_MESSAGES_BUDGET {
                break;
            }
        }
    }
}

pub fn build_user_messages_section(msgs: &mut [String]) -> String {
    apply_user_messages_budget(msgs);
    format_user_messages_section(msgs)
}

pub fn extract_user_messages_from_handoff(content: &str) -> Vec<String> {
    let mut result = Vec::new();
    if let Some(idx) = content.find(USER_MESSAGES_HEADER) {
        let after = &content[idx + USER_MESSAGES_HEADER.len()..];
        let mut current_msg: Option<String> = None;
        for line in after.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("[Active User Request")
                || trimmed.starts_with("[Active Live Task")
                || trimmed.starts_with("- [tools/files]:")
                || trimmed.starts_with("- [prior]:")
                || trimmed.starts_with("- [assistant]:")
                || (trimmed.starts_with("[SPAVN ") && !trimmed.starts_with("[SPAVN Shaken"))
            {
                break;
            }
            if let Some((_num, entry_text)) = is_user_entry_header(line) {
                if let Some(prev) = current_msg.take() {
                    let cleaned = prev.trim().to_string();
                    if !cleaned.is_empty() && !result.contains(&cleaned) {
                        result.push(cleaned);
                    }
                }
                current_msg = Some(entry_text.to_string());
            } else if let Some(cur) = &mut current_msg {
                cur.push('\n');
                cur.push_str(line);
            }
        }
        if let Some(last) = current_msg.take() {
            let cleaned = last.trim().to_string();
            if !cleaned.is_empty() && !result.contains(&cleaned) {
                result.push(cleaned);
            }
        }
        if !result.is_empty() {
            return result;
        }
    }

    // Fallback for legacy handoffs without USER_MESSAGES_HEADER
    for line in content.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("- [user]: ") {
            if let Some(clean) = clean_user_message(rest) {
                if !result.contains(&clean) {
                    result.push(clean);
                }
            }
        }
    }
    const MARKER: &str = "[Active User Request — MUST complete all items]:\n";
    if let Some((_, after)) = content.split_once(MARKER) {
        let clean = after
            .split("\n\n[Active Live Task Checklist]:")
            .next()
            .unwrap_or(after)
            .trim();
        if let Some(cleaned) = clean_user_message(clean) {
            if !result.contains(&cleaned) {
                result.push(cleaned);
            }
        }
    }

    result
}
pub fn perform_manual_compact(
    endpoint: &ModelEndpoint,
    messages: &mut Vec<ChatMessage>,
    focus: Option<&str>,
) {
    perform_compact_inner(endpoint, messages, focus, true);
}

/// Finds the git root that owns the files touched in this session (the process cwd is not
/// necessarily the project directory: spavn is often launched from $HOME).
fn repo_root_from_touched(touched_tools: &[String]) -> Option<std::path::PathBuf> {
    let cwd = std::env::current_dir().ok();
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(c) = &cwd {
        candidates.push(c.clone());
    }
    for item in touched_tools {
        let Some(start) = item.find('(') else {
            continue;
        };
        let Some(end) = item.rfind(')') else { continue };
        if end <= start + 1 {
            continue;
        }
        let raw = item[start + 1..end].trim().trim_matches('"');
        if raw.is_empty() || raw.contains("://") {
            continue;
        }
        let path = if raw.starts_with('/') {
            std::path::PathBuf::from(raw)
        } else {
            match &cwd {
                Some(c) => c.join(raw),
                None => continue,
            }
        };
        let dir = if path.is_dir() {
            path
        } else {
            match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                _ => continue,
            }
        };
        candidates.push(dir);
    }
    for c in candidates {
        if !c.exists() {
            continue;
        }
        if let Ok(out) = std::process::Command::new("git")
            .args([
                "-C",
                c.to_string_lossy().as_ref(),
                "rev-parse",
                "--show-toplevel",
            ])
            .output()
        {
            if out.status.success() {
                let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !root.is_empty() {
                    return Some(std::path::PathBuf::from(root));
                }
            }
        }
    }
    None
}

/// Collects durable failed-attempt/revert notes for the compaction summary. The LLM summary
/// prompt asks for dead ends, but local models skip the LLM round-trip entirely and a
/// summarizer can drop a line. This mechanical section is fed by a project-owned compaction
/// context provider (no harness-hardcoded doc path):
///   - `.spavn/compaction-context.md`
///   - `.spavn/compaction/*.{md,txt}`
///   - paths listed in `.spavn/compaction-context-paths` (one per line)
///
/// plus recent revert/rollback commits from git.
fn experiment_notes_for_compaction(touched_tools: &[String]) -> Option<String> {
    let root = repo_root_from_touched(touched_tools)?;
    failed_experiment_notes_at_root(&root)
}

fn collect_compaction_sources(root: &Path) -> Vec<PathBuf> {
    let mut sources: Vec<PathBuf> = Vec::new();
    let single = root.join(".spavn/compaction-context.md");
    if single.is_file() {
        sources.push(single);
    }
    let dir = root.join(".spavn/compaction");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "md" | "txt"))
                        .unwrap_or(false)
            })
            .collect();
        files.sort();
        sources.extend(files);
    }
    if let Ok(manifest) = std::fs::read_to_string(root.join(".spavn/compaction-context-paths")) {
        for line in manifest.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let p = Path::new(line);
            let resolved = if p.is_absolute() {
                p.to_path_buf()
            } else {
                root.join(p)
            };
            if resolved.is_file() {
                sources.push(resolved);
            }
        }
    }
    sources.sort();
    sources.dedup();
    sources
}

fn failed_experiment_notes_at_root(root: &Path) -> Option<String> {
    let mut sections: Vec<String> = Vec::new();
    for ctx in crate::hooks::run_compacting_hooks(root) {
        if !ctx.trim().is_empty() {
            sections.push(ctx);
        }
    }
    for source in collect_compaction_sources(root) {
        let Ok(content) = std::fs::read_to_string(&source) else {
            continue;
        };
        let blocks: Vec<&str> = content.split("\n## ").skip(1).collect();
        if blocks.is_empty() {
            let tail: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
            let start = tail.len().saturating_sub(6);
            if !tail.is_empty() {
                sections.push(tail[start..].join("\n"));
            }
            continue;
        }
        for block in blocks.iter().rev().take(4) {
            let mut lines = Vec::new();
            for (i, line) in block.lines().enumerate() {
                let t = line.trim();
                if i == 0 {
                    lines.push(format!("## {}", t));
                } else if t.starts_with("- Sonuç:")
                    || t.starts_with("- Not:")
                    || t.starts_with("- Hipotez:")
                    || t.starts_with("- Outcome:")
                    || t.starts_with("- Note:")
                {
                    lines.push(t.to_string());
                }
            }
            if lines.len() > 1 {
                sections.push(lines.join("\n"));
            }
        }
    }
    if let Ok(out) = std::process::Command::new("git")
        .args([
            "-C",
            root.to_string_lossy().as_ref(),
            "log",
            "--oneline",
            "-40",
        ])
        .output()
    {
        if out.status.success() {
            let reverts: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| {
                    let lower = l.to_lowercase();
                    lower.contains("revert")
                        || lower.contains("geri al")
                        || lower.contains("rollback")
                })
                .take(5)
                .map(|l| l.to_string())
                .collect();
            if !reverts.is_empty() {
                sections.push(format!("Git revert commits:\n{}", reverts.join("\n")));
            }
        }
    }
    if sections.is_empty() {
        return None;
    }
    let joined = sections.join("\n\n");
    let clipped: String = joined.chars().take(1500).collect();
    Some(format!(
        "[Known Failed Attempts / Reverts — do not retry without new evidence]:\n{}",
        clipped
    ))
}

pub fn perform_auto_compact(endpoint: &ModelEndpoint, messages: &mut Vec<ChatMessage>) {
    perform_compact_inner(endpoint, messages, None, false);
}

fn perform_compact_inner(
    endpoint: &ModelEndpoint,
    messages: &mut Vec<ChatMessage>,
    focus: Option<&str>,
    emit_banner: bool,
) {
    if messages.len() <= 3 {
        if emit_banner {
            println!(
                "\n{}🗜️  {}{}",
                DIM,
                tr_en(
                    "Bağlam zaten çok kısa ({0} mesaj, ~{1} token).",
                    "Context is already very short ({0} messages, ~{1} tokens)."
                )
                .replace("{0}", &messages.len().to_string())
                .replace("{1}", &estimate_tokens(messages).to_string()),
                RESET
            );
        }
        return;
    }

    let before_tok = estimate_tokens(messages);
    if let Ok(cwd) = std::env::current_dir() {
        let root = crate::rules::find_project_root(&cwd);
        let _ = crate::memory::capture_decisions_from_messages_in(&spavn_dir(), &root, messages);
    }
    let snapcompact_note = crate::snapcompact::render_compaction_note(messages);
    let active_user_idx = messages.iter().rposition(|m| {
        m.role == "user" && clean_user_message(m.content.as_deref().unwrap_or("")).is_some()
    });
    let active_user_prompt = active_user_idx
        .and_then(|idx| {
            messages[idx]
                .content
                .as_deref()
                .and_then(clean_user_message)
        })
        .or_else(|| {
            const MARKER: &str = "[Active User Request — MUST complete all items]:\n";
            messages.iter().rev().find_map(|m| {
                if m.role != "user" {
                    return None;
                }
                let c = m.content.as_deref()?;
                let (_, after) = c.split_once(MARKER)?;
                let clean = after
                    .split("\n\n[Active Live Task Checklist]:")
                    .next()
                    .unwrap_or(after)
                    .trim();
                clean_user_message(clean)
            })
        });
    let mut tail_start = if messages.len() > 6 {
        messages.len().saturating_sub(4)
    } else {
        messages.len()
    };
    if let Some(u_idx) = active_user_idx {
        if messages.len().saturating_sub(u_idx) <= 8 {
            tail_start = tail_start.min(u_idx);
        }
    }
    while tail_start > 1 && tail_start < messages.len() && messages[tail_start].role == "tool" {
        tail_start -= 1;
    }

    let mut touched_tools: Vec<String> = Vec::new();
    let mut state_changes: Vec<String> = Vec::new();
    for (idx, m) in messages.iter_mut().enumerate().skip(1) {
        if let Some(ref c) = m.content {
            if c.contains("<active_skill") {
                m.content = Some(evict_old_skill_blocks(c));
            }
        }
        if let Some(ref tcs) = m.tool_calls {
            for tc in tcs {
                if let Some(change) =
                    describe_state_change(&tc.function.name, &tc.function.arguments)
                {
                    push_state_change(&mut state_changes, change);
                }
                let summary =
                    summarize_tool_args(&tc.function.name, &tc.function.arguments, "local");
                let item = if summary.is_empty() {
                    tc.function.name.clone()
                } else {
                    format!("{}({})", tc.function.name, summary)
                };
                if !touched_tools.contains(&item) && touched_tools.len() < 32 {
                    touched_tools.push(item);
                }
            }
        }
        if idx < tail_start && m.role == "tool" {
            let shaken = match m.content.as_deref() {
                Some(c) if c.len() > 350 => (!c.contains("[SPAVN Shaken")
                    && !c.contains("...[Compacted"))
                .then(|| crate::spill::shake_tool_text("shaken-tool", c, 180, 0)),
                _ => None,
            };
            if let Some(s) = shaken {
                m.content = Some(s);
            }
        }
    }

    // The tail is kept verbatim for the next request, but "verbatim" must not mean "unbounded":
    // the shake above stops at `tail_start`, so one oversized result parked in the tail survives
    // every other guard and is re-sent on every step. Cap it, keeping the two newest results.
    let tail_total = messages.len();
    for (idx, m) in messages.iter_mut().enumerate() {
        if idx < tail_start || m.role != "tool" || idx + 2 >= tail_total {
            continue;
        }
        let shaken = match m.content.as_deref() {
            Some(c) if c.len() > crate::spill::TAIL_TOOL_MAX_BYTES => {
                (!c.contains("[SPAVN Shaken") && !c.contains("...[Compacted"))
                    .then(|| crate::spill::shake_tool_text("shaken-tool", c, 900, 500))
            }
            _ => None,
        };
        if let Some(s) = shaken {
            m.content = Some(s);
        }
    }

    if messages.len() > 6 {
        let sys = messages[0].clone();
        let mut transcript_lines = Vec::new();
        let mut user_messages = Vec::new();
        // tail_start 0 kalabiliyor (system'siz oturum): [1..0] panic yerine boş aralık.
        let shake_end = tail_start.max(1).min(messages.len());
        for m in &messages[1..shake_end] {
            if let Some(c) = &m.content {
                if m.role == "user"
                    && (c.starts_with("[SPAVN Auto-Compact")
                        || c.starts_with("[SPAVN Semantic Context Handoff"))
                {
                    // 1. Extract tools/files from older handoff
                    if let Some(idx) = c.find("- [tools/files]:") {
                        let after = &c[idx + "- [tools/files]:".len()..];
                        let line = after.lines().next().unwrap_or("").trim();
                        for item in line.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                            let owned = item.to_string();
                            if !touched_tools.contains(&owned) && touched_tools.len() < 32 {
                                touched_tools.push(owned);
                            }
                        }
                    }
                    // 1b. Carry state changes forward: they must survive every later compaction.
                    let mut prior_changes = extract_state_changes_from_handoff(c);
                    prior_changes.append(&mut state_changes);
                    for change in prior_changes {
                        push_state_change(&mut state_changes, change);
                    }

                    // 2. Extract and merge verbatim user messages from older handoff
                    let prior_users = extract_user_messages_from_handoff(c);
                    for u in prior_users {
                        if !user_messages.contains(&u) {
                            user_messages.push(u);
                        }
                    }

                    // 3. Extract prior summary/assistant lines for transcript_lines,
                    // strictly excluding user messages section, active request, live tasks, and headers.
                    let body = c
                        .split("\n\n[Active User Request")
                        .next()
                        .unwrap_or(c)
                        .split("\n\n[Active Live Task Checklist]:")
                        .next()
                        .unwrap_or(c);
                    let transcript_body = if let Some(idx) = body.find(USER_MESSAGES_HEADER) {
                        &body[..idx]
                    } else {
                        body
                    };

                    for line in transcript_body.lines().skip(1) {
                        let t = line.trim();
                        if t.is_empty() {
                            continue;
                        }
                        if t.starts_with("- [tools/files]:") {
                            continue;
                        }
                        if t == STATE_CHANGES_HEADER.trim() || t.starts_with("- [changed]") {
                            continue;
                        }
                        if t.starts_with("- [user]:") {
                            continue;
                        }
                        if t.contains("[SPAVN Auto-Compact")
                            || t.contains("[SPAVN Semantic Context")
                            || t.starts_with("[User Messages")
                        {
                            continue;
                        }
                        let formatted = if t.starts_with("- [") {
                            t.to_string()
                        } else {
                            format!("- [prior]: {}", t.trim_start_matches(['-', '*', ' ']))
                        };
                        if !transcript_lines.contains(&formatted) {
                            transcript_lines.push(formatted);
                        }
                    }
                    continue;
                } else if m.role == "user" {
                    if let Some(clean) = clean_user_message(c) {
                        if !user_messages.contains(&clean) {
                            user_messages.push(clean);
                        }
                    }
                } else if m.role == "assistant" {
                    let clean = hud::strip_internal_tags_for_display(c);
                    let snippet: String = clean
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .take(4)
                        .collect::<Vec<_>>()
                        .join(" / ")
                        .chars()
                        .take(260)
                        .collect();
                    if !snippet.is_empty() {
                        transcript_lines.push(format!("- [assistant]: {}", snippet));
                    }
                }
            }
        }

        let user_in_tail = active_user_idx.map(|u| u >= tail_start).unwrap_or(false);
        if !user_in_tail {
            if let Some(prompt) = &active_user_prompt {
                if !user_messages.contains(prompt) {
                    user_messages.push(prompt.clone());
                }
            }
        }

        let user_messages_section = build_user_messages_section(&mut user_messages);
        let state_changes_section = format_state_changes_section(&state_changes);

        const MAX_COMPACT_TRANSCRIPT_LINES: usize = 18;
        const MAX_COMPACT_PROMPT_TRANSCRIPT_CHARS: usize = 10_000;
        let omitted_transcript_lines = transcript_lines
            .len()
            .saturating_sub(MAX_COMPACT_TRANSCRIPT_LINES);
        if omitted_transcript_lines > 0 {
            let keep_from = transcript_lines.len() - MAX_COMPACT_TRANSCRIPT_LINES;
            let mut trimmed = Vec::with_capacity(MAX_COMPACT_TRANSCRIPT_LINES + 1);
            trimmed.push(format!(
                "- [prior]: (... {} older assistant summaries omitted)",
                omitted_transcript_lines
            ));
            trimmed.extend(transcript_lines.drain(keep_from..));
            transcript_lines = trimmed;
        }

        let focus_note = focus.map(|f| format!(" (Odak: {})", f)).unwrap_or_default();
        // Try LLM-powered semantic compaction on cloud endpoints (or when an explicit `/compact <focus>`
        // is requested), regardless of message count — long sessions need semantic compaction most,
        // and the input is bounded by MAX_COMPACT_TRANSCRIPT_LINES + MAX_COMPACT_PROMPT_TRANSCRIPT_CHARS.
        // On local models during auto-compact, skip the LLM round-trip to preserve local KV-cache.
        let mut llm_summary: Option<String> = None;
        let use_llm_compact = should_use_llm_compact(endpoint, focus);
        if (!transcript_lines.is_empty() || !user_messages_section.is_empty()) && use_llm_compact {
            let mut spin = LiveSpinner::start(tr_en(
                "🗜️  Bağlam LLM ile anlamsal olarak özetleniyor",
                "🗜️  Summarizing context semantically with LLM",
            ));
            let focus_instruction = focus
                .map(|f| format!("\nFocus especially on: {}", f))
                .unwrap_or_default();
            let transcript_joined = if transcript_lines.is_empty() {
                "(none)".to_string()
            } else {
                let raw = transcript_lines.join("\n");
                if raw.len() > MAX_COMPACT_PROMPT_TRANSCRIPT_CHARS {
                    format!(
                        "{}\n…(truncated)",
                        safe_utf8_prefix(&raw, MAX_COMPACT_PROMPT_TRANSCRIPT_CHARS)
                    )
                } else {
                    raw
                }
            };
            let prompt_body = format!(
                "Summarize the following coding session history into a dense, high-signal technical handoff (<450 words) preserving:\n\
                 1. Goal & User Preferences / Constraints (latest wins)\n\
                 2. Modified or Inspected Files & Key Symbols/Signatures\n\
                 3. Runtime Environment, Infra & Verified Commands (exact container/service/host names, DB/API details, test & deploy commands)\n\
                 4. Verified Facts, Decisions & Failed Dead Ends (what already failed so it is NOT retried)\n\
                 5. Current State & Exact Pending Next Steps{}\n\n\
                 Touched tools/files: {}\n\n\
                 State changes made by the agent (config/files/services it modified — keep every one):\n{}\n\n\
                 User Messages:\n{}\n\n\
                 Conversation Transcript:\n{}",
                focus_instruction,
                if touched_tools.is_empty() {
                    "(none)".to_string()
                } else {
                    touched_tools.join(", ")
                },
                if state_changes_section.is_empty() {
                    "(none)".to_string()
                } else {
                    state_changes_section.clone()
                },
                if user_messages_section.is_empty() {
                    "(none)".to_string()
                } else {
                    user_messages_section.clone()
                },
                transcript_joined
            );
            let compact_msgs = vec![
                ChatMessage::system(
                    "You are SPAVN's Context Compactor. Output ONLY the structured technical handoff summary in concise bullet points. No preamble.",
                ),
                ChatMessage::user(prompt_body),
            ];
            let empty_tools = serde_json::json!([]);
            if let Ok(res) =
                stream_chat_completion(endpoint, &compact_msgs, &empty_tools, |_| {}, |_| {})
            {
                let text = res
                    .message
                    .content
                    .or(res.message.reasoning_content)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if !text.is_empty() {
                    llm_summary = Some(text);
                }
            }
            spin.stop();
        }

        let mut new_msgs = vec![sys];
        let active_tasks = list_live_tasks();
        let tasks_handoff_suffix = if active_tasks.is_empty() {
            String::new()
        } else {
            let lines: Vec<String> = active_tasks
                .iter()
                .map(|t| {
                    let box_str = match t.status {
                        LiveTaskStatus::Done => "[x]",
                        LiveTaskStatus::InProgress => "[~]",
                        LiveTaskStatus::Pending => "[ ]",
                    };
                    format!("- {} {}", box_str, t.title)
                })
                .collect();
            format!("\n\n[Active Live Task Checklist]:\n{}", lines.join("\n"))
        };
        let preserved_user_suffix = match active_user_prompt.as_deref() {
            Some(prompt) if !user_in_tail => {
                format!(
                    "\n\n[Active User Request — MUST complete all items]:\n{}{}",
                    prompt, tasks_handoff_suffix
                )
            }
            _ => tasks_handoff_suffix,
        };
        if let Some(semantic_summary) = llm_summary {
            let mut handoff_text = format!(
                "[SPAVN Semantic Context Handoff{}]:\n{}",
                focus_note, semantic_summary
            );
            // Appended verbatim, never through the LLM: a summarizer that drops one line here is
            // exactly how the agent ends up denying a change it made itself.
            if !state_changes_section.is_empty() {
                handoff_text.push_str("\n\n");
                handoff_text.push_str(&state_changes_section);
            }
            if !user_messages_section.is_empty() {
                handoff_text.push_str("\n\n");
                handoff_text.push_str(&user_messages_section);
            }
            if let Some(notes) = experiment_notes_for_compaction(&touched_tools) {
                handoff_text.push_str("\n\n");
                handoff_text.push_str(&notes);
            }
            if !snapcompact_note.is_empty() {
                handoff_text.push_str(&snapcompact_note);
            }
            handoff_text.push_str(&preserved_user_suffix);
            new_msgs.push(ChatMessage::user(handoff_text));
        } else if !transcript_lines.is_empty()
            || !user_messages_section.is_empty()
            || !touched_tools.is_empty()
            || !state_changes_section.is_empty()
        {
            let mut summary_body = String::new();
            if !transcript_lines.is_empty() {
                summary_body.push_str(&transcript_lines.join("\n"));
            }
            if !touched_tools.is_empty() {
                if !summary_body.is_empty() {
                    summary_body.push('\n');
                }
                summary_body.push_str(&format!("- [tools/files]: {}", touched_tools.join(", ")));
            }
            if !state_changes_section.is_empty() {
                if !summary_body.is_empty() {
                    summary_body.push_str("\n\n");
                }
                summary_body.push_str(&state_changes_section);
            }
            if !user_messages_section.is_empty() {
                if !summary_body.is_empty() {
                    summary_body.push_str("\n\n");
                }
                summary_body.push_str(&user_messages_section);
            }
            if let Some(notes) = experiment_notes_for_compaction(&touched_tools) {
                if !summary_body.is_empty() {
                    summary_body.push_str("\n\n");
                }
                summary_body.push_str(&notes);
            }
            if !snapcompact_note.is_empty() {
                if !summary_body.is_empty() {
                    summary_body.push_str("\n\n");
                }
                summary_body.push_str(&snapcompact_note);
            }
            summary_body.push_str(&preserved_user_suffix);

            new_msgs.push(ChatMessage::user(
                tr_en(
                    "[SPAVN Auto-Compact Özet{0}]:\n{1}",
                    "[SPAVN Auto-Compact Summary{0}]:\n{1}",
                )
                .replace("{0}", &focus_note)
                .replace("{1}", &summary_body),
            ));
        }
        new_msgs.extend_from_slice(&messages[tail_start..]);
        *messages = new_msgs;
    }

    if emit_banner {
        let after_tok = estimate_tokens(messages);
        let saved_pct = ((before_tok.saturating_sub(after_tok)) * 100) / before_tok.max(1);
        println!(
            "\n{}{}{}",
            GREEN,
            format_compact_done_banner(before_tok, after_tok, saved_pct),
            RESET
        );
    }
}

pub fn should_use_llm_compact(endpoint: &ModelEndpoint, focus: Option<&str>) -> bool {
    focus.is_some() || (!endpoint.is_local() && !endpoint.model.contains("free"))
}

const STATE_CHANGES_HEADER: &str = "[State Changes by Agent — verified actions, do NOT deny]:";
const MAX_STATE_CHANGES: usize = 40;
const STATE_CHANGE_MAX_CHARS: usize = 220;

/// One line per state-changing tool call: file edits/writes and shell commands that
/// [`crate::spavn_engine::shell_command_mutates`] flags. Read-only probes return `None`.
fn describe_state_change(name: &str, args_json: &str) -> Option<String> {
    use crate::tools::get_str_alias;
    let val: serde_json::Value = serde_json::from_str(args_json).ok()?;
    match name {
        "edit" | "write" | "edit_file" | "write_file" => {
            let mut paths: Vec<String> = Vec::new();
            let p = get_str_alias(&val, &["path", "file_path", "file", "filepath"]);
            if !p.is_empty() {
                paths.push(p.to_string());
            }
            if let Some(files) = val.get("files").and_then(|v| v.as_array()) {
                for f in files {
                    if let Some(fp) = f.get("path").and_then(|v| v.as_str()) {
                        if !paths.iter().any(|x| x == fp) {
                            paths.push(fp.to_string());
                        }
                    }
                }
            }
            let verb = if name.starts_with("write") {
                "write"
            } else {
                "edit"
            };
            let p = paths
                .into_iter()
                .map(|p| crate::session::one_line(&p, 120))
                .collect::<Vec<_>>();
            (!p.is_empty()).then(|| format!("- [changed] {} {}", verb, p.join(", ")))
        }
        "bash" => {
            let command = get_str_alias(&val, &["command", "cmd", "script", "shell"]);
            if command.trim().is_empty() || !crate::spavn_engine::shell_command_mutates(command) {
                return None;
            }
            let host = get_str_alias(&val, &["host", "target"]);
            let host = if host.is_empty() { "local" } else { host };
            Some(format!(
                "- [changed] bash [{}] {}",
                host,
                one_line(command, STATE_CHANGE_MAX_CHARS)
            ))
        }
        _ => None,
    }
}

/// Dedups and keeps the newest [`MAX_STATE_CHANGES`] entries.
fn push_state_change(list: &mut Vec<String>, change: String) {
    list.retain(|c| c != &change);
    list.push(change);
    if list.len() > MAX_STATE_CHANGES {
        let drop = list.len() - MAX_STATE_CHANGES;
        list.drain(..drop);
    }
}

fn format_state_changes_section(changes: &[String]) -> String {
    if changes.is_empty() {
        return String::new();
    }
    format!("{}\n{}", STATE_CHANGES_HEADER, changes.join("\n"))
}

fn extract_state_changes_from_handoff(content: &str) -> Vec<String> {
    content
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("- [changed] "))
        .map(str::to_string)
        .collect()
}
pub fn format_compact_done_banner(before_tok: usize, after_tok: usize, saved_pct: usize) -> String {
    tr_en(
        "[Compact Tamamlandı]: ~{0} tok -> ~{1} tok (%{2} bağlam tasarrufu)",
        "[Compact Done]: ~{0} tok -> ~{1} tok ({2}% context saved)",
    )
    .replace("{0}", &before_tok.to_string())
    .replace("{1}", &after_tok.to_string())
    .replace("{2}", &saved_pct.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // `new_session_path`/`latest_session_path` route through `spavn_dir()`, which reads the
    // process-global `SPAVN_HOME`. The lock is the crate-wide one: prompt-building tests read the
    // same variable, and a module-local lock let them observe a swapped root mid-build.
    use crate::test_support::with_spavn_home;

    #[test]
    fn compaction_keeps_failed_experiment_notes_from_docs() {
        let dir = std::env::temp_dir().join(format!("spavn-exp-notes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::create_dir_all(dir.join(".spavn")).unwrap();
        fs::write(
            dir.join("docs/experiments.md"),
            "# Deneyler\n\n## 2026-12-14 — Eski deney\n- Hipotez: x\n- Sonuç: GERİ ALINDI\n- Not: tekrar denemeyin\n",
        )
        .unwrap();
        fs::write(
            dir.join(".spavn/compaction-context-paths"),
            "# project-owned context list\ndocs/experiments.md\n",
        )
        .unwrap();
        let notes = failed_experiment_notes_at_root(&dir).expect("notes");
        assert!(notes.contains("Eski deney"));
        assert!(notes.contains("GERİ ALINDI"));
        assert!(notes.contains("tekrar denemeyin"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_model_sidecar_is_scoped_per_session() {
        let dir = std::env::temp_dir().join(format!("spavn-model-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let a = dir.join("session-1.jsonl");
        let b = dir.join("session-2.jsonl");

        assert_eq!(load_session_model(&a), None);
        save_session_model(&a, "  anthropic:claude-opus-5-5 \n");
        save_session_model(&b, "local:qwen3");
        save_session_model(&b, "   ");
        assert_eq!(
            load_session_model(&a).as_deref(),
            Some("anthropic:claude-opus-5-5")
        );
        assert_eq!(load_session_model(&b).as_deref(), Some("local:qwen3"));
        assert!(dir.join("session-1.model").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn latest_session_path_prefers_newest_on_same_second_collision() {
        // Two sessions created in the same second produce `session-T.jsonl`
        // (created first) and `session-T-<ms>.jsonl` (created second). A
        // lexicographic sort puts the base name after the millis name (`-` < `.`),
        // so `pop()` would return the *older* base file. mtime must win.
        let home = std::env::temp_dir().join(format!("spavn-latest-test-{}", std::process::id()));
        let sessions = home.join("sessions");
        let _ = fs::create_dir_all(&sessions);

        with_spavn_home(&home, || {
            let ts = 1_700_000_000u64;
            let base = sessions.join(format!("session-{}.jsonl", ts));
            let millis = sessions.join(format!("session-{}-123.jsonl", ts));
            // base is created first (older mtime), millis second (newer mtime).
            // A short sleep guarantees distinct mtimes (APFS has ns resolution).
            fs::write(&base, "{}\n").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            fs::write(&millis, "{}\n").unwrap();

            let latest = latest_session_path().expect("a session exists");
            assert_eq!(
                latest, millis,
                "latest_session_path must return the newer (millis) session, not the older base session"
            );
        });

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn new_session_path_creates_file_and_prevents_same_second_collision() {
        // `create_new` requires write (or append) access; without `.write(true)`
        // it always returns `Err(InvalidInput)` and the file is never created.
        // This test locks in both the on-disk file creation and the
        // same-second collision guard (two sessions never share a file).
        let home =
            std::env::temp_dir().join(format!("spavn-new-session-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&home);

        with_spavn_home(&home, || {
            let p1 = new_session_path();
            let p2 = new_session_path();

            // The returned path must actually exist on disk (not just be a name).
            assert!(
                p1.exists(),
                "new_session_path must create the file on disk: {:?}",
                p1
            );
            assert!(
                p2.exists(),
                "new_session_path must create the file on disk: {:?}",
                p2
            );

            // Two calls in the same second must never resolve to the same file.
            assert_ne!(
                p1, p2,
                "two sessions in the same second must get distinct paths"
            );
        });

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn one_line_flattens_heredocs() {
        let raw = "cd ~/apps/spavn-cli\ncat > /tmp/x.sh <<'EOF'\n#!/bin/sh\necho hi\nEOF";
        assert_eq!(
            one_line(raw, SUMMARY_MAX_CHARS),
            "cd ~/apps/spavn-cli cat > /tmp/x.sh <<'EOF' #!/bin/sh echo hi EOF"
        );
    }

    #[test]
    fn one_line_strips_escapes_and_caps_width() {
        let poisoned = "\x1b[31mabcdefghij\x1b[0m";
        assert_eq!(one_line(poisoned, 4), "a…ij");
        assert_eq!(
            one_line(&"x".repeat(500), SUMMARY_MAX_CHARS)
                .chars()
                .count(),
            SUMMARY_MAX_CHARS
        );
        let cmd = "cd ~/apps/spavn-cli && cargo test memory::";
        let squeezed = one_line(cmd, 24);
        assert_eq!(squeezed.chars().count(), 24);
        assert!(squeezed.starts_with("cd ~/apps"), "{squeezed:?}");
        assert!(squeezed.ends_with("memory::"), "{squeezed:?}");
    }

    #[test]
    fn bash_summary_is_a_single_line() {
        let args = serde_json::json!({
            "command": "cd ~/apps/spavn-cli && cargo test\nprintf 'done\\n'",
            "host": "local"
        })
        .to_string();
        let summary = summarize_tool_args("bash", &args, "local");
        assert_eq!(summary, "[local] cd ~/apps/spavn-cli && cargo test");
    }

    #[test]
    fn bash_summary_drops_the_heredoc_body_but_keeps_the_path() {
        let args = serde_json::json!({
            "command": "cd ~/apps/spavn-cli && cat > /tmp/probe2.sh <<'EOF'\n#!/bin/sh\nM=\"$1\"\nEOF",
            "host": "local"
        })
        .to_string();
        let summary = summarize_tool_args("bash", &args, "local");
        assert_eq!(
            summary,
            "[local] cd ~/apps/spavn-cli && cat > /tmp/probe2.sh <<'EOF'"
        );
    }

    #[test]
    fn path_summary_is_unchanged() {
        let args = serde_json::json!({ "path": "src/hud/menus.rs" }).to_string();
        assert_eq!(
            summarize_tool_args("read", &args, "local"),
            "src/hud/menus.rs"
        );
    }

    #[test]
    fn summary_honours_the_executor_aliases() {
        let alias_path = serde_json::json!({ "file_path": "src/tools.rs" }).to_string();
        assert_eq!(
            summarize_tool_args("read", &alias_path, "local"),
            "src/tools.rs"
        );
        let alias_cmd = serde_json::json!({ "cmd": "cargo test" }).to_string();
        assert_eq!(
            summarize_tool_args("bash", &alias_cmd, "local"),
            "[local] cargo test"
        );
        let alias_host =
            serde_json::json!({ "target": "prod-server", "command": "uptime" }).to_string();
        assert_eq!(
            summarize_tool_args("bash", &alias_host, "local"),
            "[prod-server] uptime"
        );
    }

    #[test]
    fn empty_host_falls_back_to_the_default_instead_of_rendering_brackets() {
        let args = serde_json::json!({ "host": "", "command": "uptime" }).to_string();
        assert_eq!(
            summarize_tool_args("bash", &args, "local"),
            "[local] uptime"
        );
    }

    #[test]
    fn progress_target_is_structural_not_the_display_summary() {
        let bash = serde_json::json!({ "command": "cd ~/x && cargo test" }).to_string();
        assert_eq!(tool_progress_target("bash", &bash), "cargo test");
        let edit = serde_json::json!({ "file_path": "src/hud/menus.rs" }).to_string();
        assert_eq!(tool_progress_target("edit", &edit), "src/hud/menus.rs");
        assert_eq!(tool_progress_target("web", &edit), "");
    }

    #[test]
    fn repeated_compaction_preserves_active_request_and_tail_tool_outputs() {
        let ep = ModelEndpoint {
            key: "local".to_string(),
            model: "qwen-coder".to_string(),
            base_url: "http://127.0.0.1:8000/v1".to_string(),
            api_key: "local".to_string(),
            label: "Local".to_string(),
            is_local_flag: true,
            has_quota_pool: false,
            configured_context_window: None,
        };
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("Fix all 3 bugs in turn.rs and session.rs"),
        ];
        for step in 0..10 {
            msgs.push(ChatMessage {
                role: "assistant".to_string(),
                content: None,
                reasoning_content: None,
                tool_calls: Some(vec![crate::router::ToolCall {
                    id: format!("tc_{step}"),
                    call_type: "function".to_string(),
                    function: crate::router::ToolFunction {
                        name: "read".to_string(),
                        arguments: serde_json::json!({ "path": format!("src/f{step}.rs") })
                            .to_string(),
                    },
                    thought_signature: None,
                }]),
                tool_call_id: None,
                name: None,
                thought_signature: None,
            });
            msgs.push(ChatMessage::tool_result(
                format!("tc_{step}"),
                "read",
                "x".repeat(600),
            ));
        }
        perform_manual_compact(&ep, &mut msgs, None);
        let handoff_1 = msgs[1].content.clone().unwrap_or_default();
        assert!(handoff_1.contains("[Active User Request — MUST complete all items]:\nFix all 3 bugs in turn.rs and session.rs"));
        assert!(!msgs
            .last()
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .contains("...[Compacted"));

        // Add more tool steps and compact a second time
        for step in 10..18 {
            msgs.push(ChatMessage {
                role: "assistant".to_string(),
                content: None,
                reasoning_content: None,
                tool_calls: Some(vec![crate::router::ToolCall {
                    id: format!("tc_{step}"),
                    call_type: "function".to_string(),
                    function: crate::router::ToolFunction {
                        name: "read".to_string(),
                        arguments: serde_json::json!({ "path": format!("src/f{step}.rs") })
                            .to_string(),
                    },
                    thought_signature: None,
                }]),
                tool_call_id: None,
                name: None,
                thought_signature: None,
            });
            msgs.push(ChatMessage::tool_result(
                format!("tc_{step}"),
                "read",
                "y".repeat(600),
            ));
        }
        perform_manual_compact(&ep, &mut msgs, None);
        let handoff_2 = msgs[1].content.clone().unwrap_or_default();
        assert!(
            handoff_2.contains("[Active User Request — MUST complete all items]:\nFix all 3 bugs in turn.rs and session.rs"),
            "Second compaction must preserve original user request: {handoff_2}"
        );
        assert!(
            !handoff_2.contains("- [user]: [SPAVN Auto-Compact"),
            "Second compaction must not recursively nest Auto-Compact header: {handoff_2}"
        );
        assert!(!msgs
            .last()
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .contains("...[Compacted"));
    }

    #[test]
    fn compaction_shakes_oversized_tail_results_but_keeps_the_newest() {
        // Shape of the 4.5M-token session: the flood arrives mid-turn, inside the tail that
        // compaction preserves verbatim, so nothing except this pass can shrink it.
        let ep = dummy_local_endpoint();
        let mut msgs = vec![
            ChatMessage::system("system"),
            ChatMessage::user("fix the three bugs"),
        ];
        for step in 0..6 {
            msgs.push(dummy_assistant_tool_call(step));
            msgs.push(dummy_tool_result(step, 200_000));
        }
        perform_manual_compact(&ep, &mut msgs, None);
        let oversize: Vec<usize> = msgs
            .iter()
            .filter(|m| m.role == "tool")
            .map(|m| m.content.as_deref().unwrap_or("").len())
            .filter(|&n| n > 100_000)
            .collect();
        assert!(
            oversize.len() <= 2,
            "every tail result but the newest two must be shaken, still oversized: {:?}",
            oversize
        );
        let newest = msgs.iter().rev().find(|m| m.role == "tool").unwrap();
        assert_eq!(
            newest.content.as_deref().unwrap_or("").len(),
            200_000,
            "the newest tool result is what the model is reasoning over"
        );
    }

    #[test]
    fn compact_done_banner_substitutes_all_placeholders() {
        let banner = format_compact_done_banner(42200, 5900, 86);
        assert!(
            !banner.contains("{}")
                && !banner.contains("{0}")
                && !banner.contains("{1}")
                && !banner.contains("{2}"),
            "banner must not contain raw placeholders: {banner}"
        );
        assert!(
            banner.contains("42200"),
            "banner missing before_tok: {banner}"
        );
        assert!(
            banner.contains("5900"),
            "banner missing after_tok: {banner}"
        );
        assert!(banner.contains("86"), "banner missing saved_pct: {banner}");
    }

    fn dummy_local_endpoint() -> ModelEndpoint {
        ModelEndpoint {
            key: "local".to_string(),
            model: "qwen-coder".to_string(),
            base_url: "http://127.0.0.1:8000/v1".to_string(),
            api_key: "local".to_string(),
            label: "Local".to_string(),
            is_local_flag: true,
            has_quota_pool: false,
            configured_context_window: None,
        }
    }

    fn dummy_assistant_tool_call(step: usize) -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(vec![crate::router::ToolCall {
                id: format!("tc_{step}"),
                call_type: "function".to_string(),
                function: crate::router::ToolFunction {
                    name: "read".to_string(),
                    arguments: serde_json::json!({ "path": format!("src/f{step}.rs") }).to_string(),
                },
                thought_signature: None,
            }]),
            tool_call_id: None,
            name: None,
            thought_signature: None,
        }
    }

    fn dummy_assistant(text: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: Some(text.to_string()),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
            thought_signature: None,
        }
    }

    fn dummy_tool_result(step: usize, len: usize) -> ChatMessage {
        ChatMessage::tool_result(format!("tc_{step}"), "read", "x".repeat(len))
    }

    #[test]
    fn compaction_preserves_900_char_user_message_with_directive_verbatim() {
        let ep = dummy_local_endpoint();
        let filler = "A".repeat(889);
        let long_user_msg = format!("{}\ncanlıya al", filler);
        assert_eq!(long_user_msg.chars().count(), 900);

        let mut msgs = vec![
            ChatMessage::system("system"),
            ChatMessage::user(long_user_msg.clone()),
        ];
        for step in 0..10 {
            msgs.push(dummy_assistant_tool_call(step));
            msgs.push(dummy_tool_result(step, 400));
        }
        perform_manual_compact(&ep, &mut msgs, None);

        let handoff = msgs[1].content.clone().unwrap_or_default();
        assert!(
            handoff.contains(&long_user_msg),
            "Handoff must contain 900-char user message verbatim: {handoff}"
        );
        assert!(
            handoff.contains("canlıya al"),
            "Last line 'canlıya al' must survive compaction: {handoff}"
        );
        assert!(
            handoff.contains(USER_MESSAGES_HEADER),
            "Handoff must contain dedicated verbatim user section header"
        );
    }

    #[test]
    fn compaction_preserves_conflicting_user_instructions_with_override_note() {
        let ep = dummy_local_endpoint();
        let mut msgs = vec![
            ChatMessage::system("system"),
            ChatMessage::user("canlıya alma"),
            dummy_assistant("anlaşıldı"),
            ChatMessage::user("tamam canlıya al"),
        ];
        for step in 0..10 {
            msgs.push(dummy_assistant_tool_call(step));
            msgs.push(dummy_tool_result(step, 400));
        }
        perform_manual_compact(&ep, &mut msgs, None);

        let handoff = msgs[1].content.clone().unwrap_or_default();
        let pos1 = handoff
            .find("canlıya alma")
            .expect("must contain early instruction 'canlıya alma'");
        let pos2 = handoff
            .find("tamam canlıya al")
            .expect("must contain later instruction 'tamam canlıya al'");
        assert!(
            pos1 < pos2,
            "Instructions must appear in chronological order: pos1={pos1}, pos2={pos2}"
        );
        assert!(
            handoff.contains("later messages override earlier ones")
                || handoff.contains("supersede earlier conflicting ones"),
            "Handoff must contain override note explaining later instructions supersede earlier ones: {handoff}"
        );
        assert!(
            handoff.contains("U1: canlıya alma") && handoff.contains("U2: tamam canlıya al"),
            "User messages must be numbered U1..Un: {handoff}"
        );
    }

    #[test]
    fn double_compaction_preserves_both_without_nesting_or_duplication() {
        let ep = dummy_local_endpoint();
        let mut msgs = vec![
            ChatMessage::system("system"),
            ChatMessage::user("canlıya alma"),
            dummy_assistant("anlaşıldı"),
            ChatMessage::user("tamam canlıya al"),
        ];
        for step in 0..10 {
            msgs.push(dummy_assistant_tool_call(step));
            msgs.push(dummy_tool_result(step, 400));
        }
        perform_manual_compact(&ep, &mut msgs, None);
        let handoff_1 = msgs[1].content.clone().unwrap_or_default();
        assert!(handoff_1.contains("U1: canlıya alma"));
        assert!(handoff_1.contains("U2: tamam canlıya al"));

        // Second round of work
        for step in 10..20 {
            msgs.push(dummy_assistant_tool_call(step));
            msgs.push(dummy_tool_result(step, 400));
        }
        perform_manual_compact(&ep, &mut msgs, None);
        let handoff_2 = msgs[1].content.clone().unwrap_or_default();

        assert!(
            handoff_2.contains("U1: canlıya alma"),
            "Second compaction must preserve U1: {handoff_2}"
        );
        assert!(
            handoff_2.contains("U2: tamam canlıya al"),
            "Second compaction must preserve U2: {handoff_2}"
        );
        let header_count = handoff_2.matches(USER_MESSAGES_HEADER).count();
        assert_eq!(
            header_count, 1,
            "User messages header must not be nested or repeated: count={header_count}"
        );
        assert!(
            !handoff_2.contains("- [prior]: [User Messages"),
            "Must not convert User Messages header into a prior bullet"
        );
        assert!(
            !handoff_2.contains("- [prior]: U1:"),
            "Must not convert U1 into a prior bullet"
        );
        assert!(
            !handoff_2.contains("- [user]: [SPAVN Auto-Compact"),
            "Must not nest Auto-Compact header"
        );
    }

    #[test]
    fn budget_overflow_keeps_last_8_verbatim_and_truncates_oldest_long_messages() {
        let mut messages = Vec::new();
        // Create 12 user messages of 2000 chars each = 24,000 chars (exceeds 16,000 budget)
        for i in 1..=12 {
            messages.push(format!("msg_{:02}: {}", i, "Z".repeat(1990)));
        }
        assert_eq!(messages.len(), 12);
        for m in &messages {
            assert!(m.chars().count() > 500);
        }

        apply_user_messages_budget(&mut messages);

        // Messages 1..4 (indices 0..3) are the oldest candidate messages
        assert!(
            messages[0].contains("… [kısaltıldı: tamamı oturum dosyasında]"),
            "Oldest long message must be truncated: {}",
            messages[0]
        );
        assert_eq!(
            messages[0].chars().take(400).collect::<String>(),
            format!("msg_01: {}", "Z".repeat(392))
        );

        // The last 8 messages (indices 4..11, msgs 5..12) MUST be kept verbatim!
        for (i, msg) in messages.iter().enumerate().skip(4).take(8) {
            assert!(
                !msg.contains("… [kısaltıldı:"),
                "Message index {i} is in last 8 and must be kept verbatim!"
            );
            assert_eq!(
                msg.chars().count(),
                1998,
                "Message index {i} must have original length preserved"
            );
        }

        // Short messages (<= 500 chars) are never truncated even if before the last 8
        let mut mixed = vec![
            "short early instruction".to_string(),
            format!("long early: {}", "X".repeat(15000)),
            format!("long second: {}", "Y".repeat(15000)),
        ];
        for i in 1..=8 {
            mixed.push(format!("recent_{i}"));
        }
        apply_user_messages_budget(&mut mixed);
        assert_eq!(
            mixed[0], "short early instruction",
            "Short message (<=500 chars) must never be truncated even on budget overflow"
        );
    }

    #[test]
    fn internal_spavn_blocks_and_gate_messages_stripped() {
        let raw_with_role =
            "[SPAVN ROLE: CODER] Implement the requested change cleanly.\n\nreal user prompt 1";
        assert_eq!(
            clean_user_message(raw_with_role),
            Some("real user prompt 1".to_string())
        );

        let raw_with_artifacts = "<spavn_knowledge_artifacts>\nrepo map\n</spavn_knowledge_artifacts>\n\nreal user prompt 2";
        assert_eq!(
            clean_user_message(raw_with_artifacts),
            Some("real user prompt 2".to_string())
        );

        let raw_with_both = "[SPAVN ROLE: CODER] preamble\n\n<spavn_knowledge_artifacts>\nstuff\n</spavn_knowledge_artifacts>\n\ncanlıya al";
        assert_eq!(
            clean_user_message(raw_with_both),
            Some("canlıya al".to_string())
        );

        // Unclosed literal tag names must not truncate the user's message.
        let unclosed = "what is <active_skill in spavn and why does it break?";
        assert_eq!(strip_spavn_internal_blocks(unclosed), unclosed);

        // Single-newline role header must strip only its own line, never the first paragraph.
        let single_nl = "[ROLE: CODER]\nfirst paragraph\n\nsecond paragraph";
        assert_eq!(
            strip_spavn_internal_blocks(single_nl),
            "first paragraph\n\nsecond paragraph"
        );

        // clean_user_preview must preserve user text before trailing <active_skill>.
        let preview = clean_user_preview(
            "telya kalan neler var\n\n<active_skill name=\"telya\" path=\"/tmp/telya.md\">\n# Skill\n</active_skill>",
        );
        assert_eq!(preview, "telya kalan neler var");

        let gate_verification = "[SPAVN VERIFICATION GATE]: You modified file(s)...";
        assert_eq!(clean_user_message(gate_verification), None);

        let gate_length = "[SPAVN LENGTH-STOP RECOVERY]: Your previous response...";
        assert_eq!(clean_user_message(gate_length), None);

        let gate_claim = "[SPAVN CLAIM GATE]: Claim not verified...";
        assert_eq!(clean_user_message(gate_claim), None);

        let auto_compact = "[SPAVN Auto-Compact Özet]: ...";
        assert_eq!(clean_user_message(auto_compact), None);

        let steering =
            "[LIVE USER STEERING INSTRUCTION — Prioritize this immediately]: revert that commit";
        assert_eq!(
            clean_user_message(steering),
            Some("revert that commit".to_string())
        );
    }

    #[test]
    fn repair_interrupted_session_heals_orphan_tool_calls_and_detects_unfinished_turns() {
        use crate::router::{ToolCall, ToolFunction};

        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("fix bug"),
            ChatMessage {
                role: "assistant".into(),
                content: None,
                reasoning_content: None,
                thought_signature: None,
                tool_calls: Some(vec![
                    ToolCall {
                        id: "c1".into(),
                        call_type: "function".into(),
                        thought_signature: None,
                        function: ToolFunction {
                            name: "read".into(),
                            arguments: r#"{"path":"a.rs"}"#.into(),
                        },
                    },
                    ToolCall {
                        id: "c2".into(),
                        call_type: "function".into(),
                        thought_signature: None,
                        function: ToolFunction {
                            name: "edit".into(),
                            arguments: r#"{"path":"a.rs"}"#.into(),
                        },
                    },
                ]),
                tool_call_id: None,
                name: None,
            },
            ChatMessage::tool_result("c1", "read", "ok"),
        ];

        let rep = repair_interrupted_session(&mut msgs);
        assert_eq!(rep.orphaned_tool_calls_repaired, 1);
        assert!(rep.has_unfinished_turn);
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[4].tool_call_id.as_deref(), Some("c2"));
        assert!(msgs[4]
            .content
            .as_deref()
            .unwrap_or("")
            .contains("SPAVN RESTORE"));

        // Once completed with a final assistant message, nothing is unfinished.
        msgs.push(ChatMessage {
            role: "assistant".into(),
            content: Some("done".into()),
            reasoning_content: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        });
        let rep2 = repair_interrupted_session(&mut msgs);
        assert_eq!(rep2.orphaned_tool_calls_repaired, 0);
        assert!(!rep2.has_unfinished_turn);
    }

    #[test]
    fn should_use_llm_compact_enabled_for_cloud_and_explicit_focus() {
        let cloud = ModelEndpoint {
            key: "cloud".to_string(),
            model: "gemini-4-neon-medium".to_string(),
            base_url: "https://example.invalid/v1".to_string(),
            api_key: "k".to_string(),
            label: "Cloud".to_string(),
            is_local_flag: false,
            has_quota_pool: false,
            configured_context_window: None,
        };
        let local = ModelEndpoint {
            model: "qwen-coder".to_string(),
            base_url: "http://127.0.0.1:8000/v1".to_string(),
            is_local_flag: true,
            ..cloud.clone()
        };
        let free = ModelEndpoint {
            model: "gemini-free".to_string(),
            ..cloud.clone()
        };
        assert!(should_use_llm_compact(&cloud, None));
        assert!(!should_use_llm_compact(&local, None));
        assert!(should_use_llm_compact(&local, Some("formulas")));
        assert!(!should_use_llm_compact(&free, None));
        assert!(should_use_llm_compact(&free, Some("formulas")));
    }

    #[test]
    fn rewrite_session_is_atomic_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!("spavn-sess-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let session = dir.join("session-test.jsonl");
        let msgs = vec![
            ChatMessage::user("first".to_string()),
            ChatMessage::user("second".to_string()),
        ];
        rewrite_session(&session, &msgs);
        let loaded = load_session(&session);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].content.as_deref(), Some("first"));
        assert_eq!(loaded[1].content.as_deref(), Some("second"));

        // No leftover .tmp files in the directory.
        let leftover: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover.is_empty(), "leftover tmp files: {leftover:?}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&session).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "session file must be 0600, got {:o}", mode);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_compaction_caps_transcript_lines_for_long_sessions() {
        let local = ModelEndpoint {
            key: "local".to_string(),
            model: "qwen-coder".to_string(),
            base_url: "http://127.0.0.1:8000/v1".to_string(),
            api_key: "local".to_string(),
            label: "Local".to_string(),
            is_local_flag: true,
            has_quota_pool: false,
            configured_context_window: None,
        };
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("Investigate formula issues"),
        ];
        for step in 0..35 {
            msgs.push(ChatMessage {
                role: "assistant".to_string(),
                content: Some(format!("Step {} completed with analysis details", step)),
                reasoning_content: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            });
        }
        perform_manual_compact(&local, &mut msgs, None);
        let handoff = msgs[1].content.as_deref().unwrap_or("");
        assert!(
            handoff.contains("older assistant summaries omitted"),
            "expected omission marker, got:\n{handoff}"
        );
        assert!(
            handoff.contains("Step 30 completed"),
            "newest summaries must remain"
        );
        assert!(
            !handoff.contains("Step 0 completed"),
            "oldest summaries must be trimmed"
        );
    }

    #[test]
    fn estimate_tokens_matches_hud_and_counts_tool_calls() {
        let msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("hello"),
            dummy_assistant_tool_call(1),
            dummy_tool_result(1, 400),
        ];
        assert_eq!(
            estimate_tokens(&msgs),
            crate::hud::estimate_messages_tokens(&msgs)
        );
        let without_tool = vec![ChatMessage::system("sys"), ChatMessage::user("hello")];
        assert!(estimate_tokens(&msgs) > estimate_tokens(&without_tool));
    }

    fn bash_call(id: &str, host: &str, command: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(vec![crate::router::ToolCall {
                id: id.to_string(),
                call_type: "function".to_string(),
                function: crate::router::ToolFunction {
                    name: "bash".to_string(),
                    arguments: serde_json::json!({ "command": command, "host": host }).to_string(),
                },
                thought_signature: None,
            }]),
            tool_call_id: None,
            name: None,
            thought_signature: None,
        }
    }

    #[test]
    fn compaction_keeps_agent_state_changes_across_repeated_compactions() {
        let ep = dummy_local_endpoint();
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("local modelleri ayarla"),
            bash_call(
                "b1",
                "m3",
                "cp -p ~/.config/llama-swap/config.yaml /tmp/bak && sed -i '' 's/-c 262144/-c 131072/' ~/.config/llama-swap/config.yaml",
            ),
            ChatMessage::tool_result("b1", "bash", "ok"),
            bash_call("b2", "m3", "grep -n ctx ~/.config/llama-swap/config.yaml"),
            ChatMessage::tool_result("b2", "bash", "4: -c 131072"),
        ];
        for step in 0..8 {
            msgs.push(dummy_assistant_tool_call(step));
            msgs.push(dummy_tool_result(step, 400));
        }
        perform_manual_compact(&ep, &mut msgs, None);
        let h1 = msgs[1].content.clone().unwrap_or_default();
        assert!(h1.contains(STATE_CHANGES_HEADER), "{h1}");
        assert!(h1.contains("- [changed] bash [m3] cp -p ~/.config/llama-swap/config.yaml"));
        let section = &h1[h1.find(STATE_CHANGES_HEADER).unwrap()..];
        assert!(
            !section.contains("[changed] bash [m3] grep"),
            "read-only probes are not state changes: {section}"
        );

        // A later write plus a second compaction: the first change must still be there, once.
        msgs.push(ChatMessage {
            role: "assistant".to_string(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(vec![crate::router::ToolCall {
                id: "w1".to_string(),
                call_type: "function".to_string(),
                function: crate::router::ToolFunction {
                    name: "write".to_string(),
                    arguments: serde_json::json!({ "path": "src/new.rs", "content": "x" })
                        .to_string(),
                },
                thought_signature: None,
            }]),
            tool_call_id: None,
            name: None,
            thought_signature: None,
        });
        msgs.push(ChatMessage::tool_result("w1", "write", "ok"));
        for step in 20..28 {
            msgs.push(dummy_assistant_tool_call(step));
            msgs.push(dummy_tool_result(step, 400));
        }
        perform_manual_compact(&ep, &mut msgs, None);
        let h2 = msgs[1].content.clone().unwrap_or_default();
        assert_eq!(h2.matches(STATE_CHANGES_HEADER).count(), 1, "{h2}");
        assert_eq!(
            h2.matches("cp -p ~/.config/llama-swap/config.yaml").count(),
            1,
            "{h2}"
        );
        assert!(h2.contains("- [changed] write src/new.rs"), "{h2}");
    }

    #[test]
    fn archive_before_compact_keeps_the_full_session_outside_listings() {
        let dir = std::env::temp_dir().join(format!(
            "spavn-precompact-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let session = dir.join("session-42.jsonl");
        let full = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("u1"),
            dummy_assistant("DEVSTRAL_OK"),
        ];
        rewrite_session(&session, &full);

        let a1 = archive_session_before_compact(&session).expect("first archive");
        rewrite_session(&session, &full[..2]);
        let a2 = archive_session_before_compact(&session).expect("second archive");
        assert_ne!(
            a1, a2,
            "a second compaction must not overwrite the first archive"
        );
        assert!(fs::read_to_string(&a1).unwrap().contains("DEVSTRAL_OK"));
        assert!(!fs::read_to_string(&a2).unwrap().contains("DEVSTRAL_OK"));
        let jsonl: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("jsonl"))
            .collect();
        assert_eq!(jsonl.len(), 1, "archives must not show up as sessions");
        assert!(archive_session_before_compact(&dir.join("missing.jsonl")).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_model_history_records_each_switch_once() {
        let dir = std::env::temp_dir().join(format!(
            "spavn-model-hist-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let session = dir.join("session-7.jsonl");
        assert!(load_session_model_history(&session).is_empty());
        for key in [
            "deepseek-v4.1-flash",
            "deepseek-v4.1-flash",
            " ",
            "claude-opus-5-5-medium",
            "claude-opus-5-5-medium",
            "deepseek-v4.1-flash",
        ] {
            record_session_model_use(&session, key);
        }
        let keys: Vec<String> = load_session_model_history(&session)
            .into_iter()
            .map(|(_, k)| k)
            .collect();
        assert_eq!(
            keys,
            [
                "deepseek-v4.1-flash",
                "claude-opus-5-5-medium",
                "deepseek-v4.1-flash"
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
