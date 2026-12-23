mod client;
mod protocol;

pub use client::*;
pub use protocol::*;

use super::*;
use crate::config::{home_dir, load_user_config};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

type ClientKey = (String, PathBuf);
static CLIENT_CACHE: Mutex<Option<HashMap<ClientKey, Arc<LspClient>>>> = Mutex::new(None);

/// Retrieves or spawns an LSP client cached by (server_binary, workspace_root).
fn get_or_spawn_client(
    server_bin: &Path,
    args: &[String],
    workspace_root: &Path,
) -> Result<Arc<LspClient>, String> {
    let key = (
        server_bin.to_string_lossy().to_string(),
        workspace_root.to_path_buf(),
    );
    let mut guard = CLIENT_CACHE
        .lock()
        .map_err(|_| "LSP client cache lock poisoned")?;
    let map = guard.get_or_insert_with(HashMap::new);

    if let Some(existing) = map.get(&key) {
        if existing.is_alive() {
            return Ok(Arc::clone(existing));
        } else {
            map.remove(&key);
        }
    }

    let client = LspClient::spawn(server_bin, args, workspace_root)?;
    map.insert(key, Arc::clone(&client));
    Ok(client)
}

fn wait_for_diagnostics(client: &LspClient, uri: &str, timeout: Duration) -> Vec<Value> {
    let start = Instant::now();
    let (lock, cvar) = &*client.diag_notify;
    let norm_target = normalize_uri(uri);
    let target_path = uri_to_path(uri);

    loop {
        {
            if let Ok(store) = client.diagnostics.lock() {
                if let Some(diags) = store.get(&norm_target).or_else(|| store.get(uri)) {
                    return diags.clone();
                }
                if let Some(ref tp) = target_path {
                    for (k, v) in store.iter() {
                        if let Some(kp) = uri_to_path(k) {
                            if &kp == tp {
                                return v.clone();
                            }
                        }
                    }
                }
            }
        }

        let elapsed = start.elapsed();
        if elapsed >= timeout {
            break;
        }
        let remaining = timeout - elapsed;

        if let Ok(flag_guard) = lock.lock() {
            let _ = cvar.wait_timeout(flag_guard, remaining.min(Duration::from_millis(200)));
        }
    }

    if let Ok(store) = client.diagnostics.lock() {
        if let Some(diags) = store.get(&norm_target).or_else(|| store.get(uri)) {
            return diags.clone();
        }
        if let Some(ref tp) = target_path {
            for (k, v) in store.iter() {
                if let Some(kp) = uri_to_path(k) {
                    if &kp == tp {
                        return v.clone();
                    }
                }
            }
        }
    }
    Vec::new()
}

/// Formats severe LSP diagnostics (Error=1, Warning=2) into a compact inline feedback block
/// appended to `edit`/`write` responses. Returns empty string when there are no errors/warnings.
pub(crate) fn format_warm_diagnostics(diags: &[Value], display_path: &str) -> String {
    let mut lines = Vec::new();
    for d in diags {
        let sev = d.get("severity").and_then(|v| v.as_u64()).unwrap_or(1);
        if sev > 2 {
            continue;
        }
        let label = if sev == 1 { "error" } else { "warning" };
        let line = d
            .pointer("/range/start/line")
            .and_then(|v| v.as_u64())
            .map(|l| l + 1)
            .unwrap_or(0);
        let col = d
            .pointer("/range/start/character")
            .and_then(|v| v.as_u64())
            .map(|c| c + 1)
            .unwrap_or(0);
        let msg = d
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .trim();
        if !msg.is_empty() {
            lines.push(format!("  L{}:{}: [{}] {}", line, col, label, msg));
            if lines.len() >= 6 {
                break;
            }
        }
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!(
            "
[LSP DIAGNOSTICS for {}]:
{}",
            display_path,
            lines.join(
                "
"
            )
        )
    }
}

fn server_bin_matches_spec(cached_server_bin: &str, expected_command: &str) -> bool {
    if cached_server_bin == expected_command {
        return true;
    }
    let cached_name = Path::new(cached_server_bin).file_name();
    let expected_name = Path::new(expected_command).file_name();
    cached_name.is_some() && cached_name == expected_name
}

/// Zero-cold-start LSP feedback after `edit`/`write`: if a live LSP client for `file_path`'s
/// language is *already* warm in `CLIENT_CACHE` for a workspace containing `file_path`, pushes
/// `didChange` and waits up to 600ms for fresh diagnostics. Never spawns a new language server
/// (returns `""` in 0ms when cold or for non-LSP files like `.md`/`.toml`/`.json`).
pub(crate) fn quick_warm_diagnostics(file_path: &Path) -> String {
    if !file_path.is_file() {
        return String::new();
    }
    let ext = file_path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let Some(spec) = get_server_spec_for_ext(ext) else {
        return String::new();
    };
    let norm_file = normalize_path(file_path);
    let warm_client: Option<(Arc<LspClient>, PathBuf)> = {
        let Ok(guard) = CLIENT_CACHE.lock() else {
            return String::new();
        };
        guard.as_ref().and_then(|map| {
            map.iter()
                .filter(|((server_bin, ws), client)| {
                    server_bin_matches_spec(server_bin, &spec.command)
                        && client.is_alive()
                        && norm_file.starts_with(normalize_path(ws))
                })
                .max_by_key(|((_, ws), _)| ws.as_os_str().len())
                .map(|((_, ws), client)| (Arc::clone(client), ws.clone()))
        })
    };
    let Some((client, ws_root)) = warm_client else {
        return String::new();
    };
    let uri = path_to_uri(&norm_file);
    let norm_uri = normalize_uri(&uri);
    if let Ok(mut store) = client.diagnostics.lock() {
        store.remove(&norm_uri);
        store.remove(&uri);
    }
    if client.ensure_document_open(&uri, &norm_file).is_err() {
        return String::new();
    }
    let diags = wait_for_diagnostics(&client, &uri, Duration::from_millis(600));
    let rel = norm_file
        .strip_prefix(normalize_path(&ws_root))
        .unwrap_or(&norm_file)
        .to_string_lossy()
        .to_string();
    format_warm_diagnostics(&diags, &rel)
}

fn format_diagnostics(diags: &[Value], uri: &str, workspace_root: &Path) -> String {
    let norm_workspace = normalize_path(workspace_root);
    let rel_path = uri_to_path(uri)
        .and_then(|p| {
            let norm_p = normalize_path(&p);
            norm_p
                .strip_prefix(&norm_workspace)
                .ok()
                .map(|r| r.to_string_lossy().replace('\\', "/"))
        })
        .unwrap_or_else(|| {
            uri_to_path(uri)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|| uri.to_string())
        });

    if diags.is_empty() {
        return format!("(No diagnostics reported for {})", rel_path);
    }
    let mut lines = Vec::new();
    for d in diags {
        let range = d.get("range");
        let start_line = range
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("line"))
            .and_then(|l| l.as_u64())
            .unwrap_or(0) as u32;
        let start_char = range
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("character"))
            .and_then(|c| c.as_u64())
            .unwrap_or(0) as u32;

        let severity = match d.get("severity").and_then(|s| s.as_u64()).unwrap_or(1) {
            1 => "error",
            2 => "warning",
            3 => "info",
            4 => "hint",
            _ => "diagnostic",
        };

        let message = d
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .trim();

        lines.push(format!(
            "{}:{}:{} [{}] {}",
            rel_path,
            start_line + 1,
            start_char + 1,
            severity,
            message
        ));
    }
    lines.join("\n")
}

/// Extracts a single-line trimmed source preview from a file at 0-based `line_0based`.
fn get_line_preview(uri: &str, line_0based: u32) -> Option<String> {
    let path = uri_to_path(uri)?;
    let content = fs::read_to_string(&path).ok()?;
    let line = content.lines().nth(line_0based as usize)?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() > 120 {
        let truncated: String = trimmed.chars().take(117).collect();
        Some(format!("{}...", truncated))
    } else {
        Some(trimmed.to_string())
    }
}

/// Formats a single location as `path:line:col: preview`.
fn format_location(
    loc_uri: &str,
    line_0based: u32,
    char_0based: u32,
    workspace_root: &Path,
) -> String {
    let line_1based = line_0based + 1;
    let col_1based = char_0based + 1;
    let norm_workspace = normalize_path(workspace_root);
    let display_path = if let Some(path) = uri_to_path(loc_uri) {
        let norm_path = normalize_path(&path);
        if let Ok(rel) = norm_path.strip_prefix(&norm_workspace) {
            rel.to_string_lossy().to_string()
        } else {
            norm_path.to_string_lossy().to_string()
        }
    } else {
        loc_uri.to_string()
    };

    let preview = get_line_preview(loc_uri, line_0based);
    if let Some(prev) = preview {
        format!("{}:{}:{}: {}", display_path, line_1based, col_1based, prev)
    } else {
        format!("{}:{}:{}", display_path, line_1based, col_1based)
    }
}

/// Parses locations from LSP response (Location, Location[], or LocationLink[]).
fn parse_locations(res: &Value) -> Vec<(String, u32, u32)> {
    let mut locs = Vec::new();
    match res {
        Value::Object(map) => {
            if let (Some(uri), Some(range)) =
                (map.get("uri").and_then(|u| u.as_str()), map.get("range"))
            {
                let line = range
                    .get("start")
                    .and_then(|s| s.get("line"))
                    .and_then(|l| l.as_u64())
                    .unwrap_or(0) as u32;
                let character = range
                    .get("start")
                    .and_then(|s| s.get("character"))
                    .and_then(|c| c.as_u64())
                    .unwrap_or(0) as u32;
                locs.push((uri.to_string(), line, character));
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Some(target_uri) = item.get("targetUri").and_then(|u| u.as_str()) {
                    let range = item
                        .get("targetSelectionRange")
                        .or_else(|| item.get("targetRange"));
                    let line = range
                        .and_then(|r| r.get("start"))
                        .and_then(|s| s.get("line"))
                        .and_then(|l| l.as_u64())
                        .unwrap_or(0) as u32;
                    let character = range
                        .and_then(|r| r.get("start"))
                        .and_then(|s| s.get("character"))
                        .and_then(|c| c.as_u64())
                        .unwrap_or(0) as u32;
                    locs.push((target_uri.to_string(), line, character));
                } else if let Some(uri) = item.get("uri").and_then(|u| u.as_str()) {
                    let range = item.get("range");
                    let line = range
                        .and_then(|r| r.get("start"))
                        .and_then(|s| s.get("line"))
                        .and_then(|l| l.as_u64())
                        .unwrap_or(0) as u32;
                    let character = range
                        .and_then(|r| r.get("start"))
                        .and_then(|s| s.get("character"))
                        .and_then(|c| c.as_u64())
                        .unwrap_or(0) as u32;
                    locs.push((uri.to_string(), line, character));
                }
            }
        }
        _ => {}
    }
    locs
}

/// Formats a list of locations, capping at `cap` items.
fn format_location_results(
    locs: &[(String, u32, u32)],
    workspace_root: &Path,
    cap: usize,
) -> String {
    if locs.is_empty() {
        return "(No results found)".to_string();
    }
    let total = locs.len();
    let display_count = total.min(cap);
    let mut lines = Vec::new();
    for (uri, line, col) in &locs[..display_count] {
        lines.push(format_location(uri, *line, *col, workspace_root));
    }
    if total > cap {
        lines.push(format!("[Showing first {} of {} results]", cap, total));
    }
    lines.join("\n")
}

/// Flattens hierarchical DocumentSymbol responses recursively with lines and previews.
fn flatten_document_symbols(items: &[Value], uri: &str, depth: usize, out: &mut Vec<String>) {
    for item in items {
        let name = item
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("<unnamed>");
        let kind_num = item.get("kind").and_then(|k| k.as_u64()).unwrap_or(0);
        let kind_str = symbol_kind_name(kind_num);

        let sel_range = item.get("selectionRange").or_else(|| item.get("range"));
        let line_0 = sel_range
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("line"))
            .and_then(|l| l.as_u64())
            .unwrap_or(0) as u32;
        let char_0 = sel_range
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("character"))
            .and_then(|c| c.as_u64())
            .unwrap_or(0) as u32;

        let indent = "  ".repeat(depth);
        let preview = get_line_preview(uri, line_0).unwrap_or_default();
        let prev_suffix = if preview.is_empty() {
            String::new()
        } else {
            format!(": {}", preview)
        };

        out.push(format!(
            "{}{:>4}:{:>2} [{}] {}{}",
            indent,
            line_0 + 1,
            char_0 + 1,
            kind_str,
            name,
            prev_suffix
        ));

        if let Some(children) = item.get("children").and_then(|c| c.as_array()) {
            flatten_document_symbols(children, uri, depth + 1, out);
        }
    }
}

/// Formats flat SymbolInformation responses (from documentSymbol or workspace/symbol).
fn format_flat_symbols(items: &[Value], workspace_root: &Path, out: &mut Vec<String>) {
    for item in items {
        let name = item
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("<unnamed>");
        let kind_num = item.get("kind").and_then(|k| k.as_u64()).unwrap_or(0);
        let kind_str = symbol_kind_name(kind_num);
        let container = item
            .get("containerName")
            .and_then(|c| c.as_str())
            .unwrap_or("");

        if let Some(loc) = item.get("location") {
            let uri = loc.get("uri").and_then(|u| u.as_str()).unwrap_or("");
            let range = loc.get("range");
            let line_0 = range
                .and_then(|r| r.get("start"))
                .and_then(|s| s.get("line"))
                .and_then(|l| l.as_u64())
                .unwrap_or(0) as u32;
            let char_0 = range
                .and_then(|r| r.get("start"))
                .and_then(|s| s.get("character"))
                .and_then(|c| c.as_u64())
                .unwrap_or(0) as u32;

            let norm_workspace = normalize_path(workspace_root);
            let path_str = uri_to_path(uri)
                .and_then(|p| {
                    let norm_p = normalize_path(&p);
                    norm_p
                        .strip_prefix(&norm_workspace)
                        .ok()
                        .map(|r| r.to_string_lossy().to_string())
                })
                .unwrap_or_else(|| uri.to_string());

            let container_suffix = if container.is_empty() {
                String::new()
            } else {
                format!(" ({})", container)
            };

            let preview = get_line_preview(uri, line_0).unwrap_or_default();
            let prev_suffix = if preview.is_empty() {
                String::new()
            } else {
                format!(": {}", preview)
            };

            out.push(format!(
                "{}:{}:{} [{}] {}{}{}",
                path_str,
                line_0 + 1,
                char_0 + 1,
                kind_str,
                name,
                container_suffix,
                prev_suffix
            ));
        }
    }
}

/// Formats LSP hover contents.
fn format_hover_content(hover_res: &Value) -> String {
    if hover_res.is_null() {
        return "(No hover information available)".to_string();
    }
    let contents = match hover_res.get("contents") {
        Some(c) => c,
        None => return "(No hover contents)".to_string(),
    };

    let mut parts = Vec::new();
    match contents {
        Value::String(s) => parts.push(s.clone()),
        Value::Object(obj) => {
            if let Some(val) = obj.get("value").and_then(|v| v.as_str()) {
                parts.push(val.to_string());
            }
        }
        Value::Array(items) => {
            for it in items {
                match it {
                    Value::String(s) => parts.push(s.clone()),
                    Value::Object(obj) => {
                        if let Some(val) = obj.get("value").and_then(|v| v.as_str()) {
                            parts.push(val.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    if parts.is_empty() {
        "(No hover information available)".to_string()
    } else {
        parts.join("\n\n")
    }
}

/// Fallback to ripgrep regex heuristics when no language server binary is available.
fn exec_lsp_heuristic_fallback(
    ctx: &mut ToolContext,
    op: &str,
    raw_path: &str,
    symbol: &str,
    ext: &str,
    reason: &str,
) -> String {
    let label = if ext.is_empty() {
        format!("[heuristic: no language server available ({})]\n", reason)
    } else {
        format!(
            "[heuristic: no language server for .{} ({})]\n",
            ext, reason
        )
    };

    if op == "symbols" || (symbol.is_empty() && !raw_path.is_empty() && raw_path != ".") {
        let target = ctx.resolve_local_path(raw_path);
        if target.is_file() {
            if let Ok(content) = fs::read_to_string(&target) {
                let mut syms = Vec::new();
                for (idx, line) in content.lines().enumerate() {
                    if is_structural_outline_line(line) {
                        syms.push(format!("{:>4}: {}", idx + 1, line.trim()));
                    }
                }
                if syms.is_empty() {
                    return format!("{}(No structural symbols found in file)", label);
                }
                return format!("{}{}", label, syms.join("\n"));
            }
        }
        return format!(
            "{}{}",
            label,
            build_live_project_signatures(&target.to_string_lossy())
        );
    }

    if symbol.is_empty() {
        return format!("{}LSP error: missing 'symbol' parameter.", label);
    }

    let is_def = op == "definition" || op == "def";
    let pattern = if is_def {
        format!(
            r"(fn|struct|enum|trait|type|const|let|static|def|class|function|interface|func)\s+{}\b",
            symbol
        )
    } else {
        format!(r"\b{}\b", symbol)
    };

    let search_res = exec_search(
        ctx,
        &json!({
            "pattern": pattern,
            "path": raw_path,
            "context": if is_def { 6 } else { 0 }
        }),
    );
    format!("{}{}", label, search_res)
}

fn lsp_byte_offset(content: &str, line: usize, character_utf16: usize) -> usize {
    let mut offset = 0usize;
    for (idx, line_text) in content.split_inclusive('\n').enumerate() {
        if idx == line {
            let mut units = 0usize;
            for ch in line_text.chars() {
                if units >= character_utf16 {
                    return offset;
                }
                units += ch.len_utf16();
                offset += ch.len_utf8();
            }
            return offset;
        }
        offset += line_text.len();
    }
    content.len()
}

fn apply_text_edits_to_path(path: &Path, edits: &[Value]) -> Result<usize, String> {
    let content =
        fs::read_to_string(path).map_err(|e| format!("read {}: {}", path.display(), e))?;
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    for edit in edits {
        let range = edit.get("range").ok_or("text edit missing range")?;
        let start_line = range
            .pointer("/start/line")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let start_char = range
            .pointer("/start/character")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let end_line = range
            .pointer("/end/line")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let end_char = range
            .pointer("/end/character")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let new_text = edit.get("newText").and_then(Value::as_str).unwrap_or("");
        let start = lsp_byte_offset(&content, start_line, start_char);
        let end = lsp_byte_offset(&content, end_line, end_char).max(start);
        replacements.push((start, end, new_text.to_string()));
    }
    if replacements.is_empty() {
        return Ok(0);
    }
    // Apply from the end so earlier offsets stay valid.
    replacements.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let mut updated = content;
    for (start, end, text) in &replacements {
        if *start <= updated.len() && *end <= updated.len() && *start <= *end {
            updated.replace_range(*start..*end, text);
        }
    }
    fs::write(path, updated).map_err(|e| format!("write {}: {}", path.display(), e))?;
    Ok(replacements.len())
}

fn path_within_root(path: &Path, root: &Path) -> bool {
    let root_abs = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let candidate = if path.exists() {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    } else {
        let parent = path.parent().unwrap_or(path);
        let parent_abs = parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf());
        match path.file_name() {
            Some(name) => parent_abs.join(name),
            None => parent_abs,
        }
    };
    candidate.starts_with(&root_abs)
}

fn apply_workspace_edit(edit: &Value, root: &Path) -> Result<String, String> {
    let mut by_path: HashMap<PathBuf, Vec<Value>> = HashMap::new();
    if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        for (uri, edits) in changes {
            let Some(path) = uri_to_path(uri) else {
                continue;
            };
            if !path_within_root(&path, root) {
                return Err(format!(
                    "workspace edit path is outside project root: {}",
                    path.display()
                ));
            }
            if let Some(arr) = edits.as_array() {
                by_path.entry(path).or_default().extend(arr.iter().cloned());
            }
        }
    }
    let mut resource_lines = Vec::new();
    if let Some(doc_changes) = edit.get("documentChanges").and_then(Value::as_array) {
        for change in doc_changes {
            let kind = change.get("kind").and_then(Value::as_str).unwrap_or("edit");
            if kind == "create" || kind == "delete" || kind == "rename" {
                let old_uri = change
                    .get("oldUri")
                    .or_else(|| change.get("uri"))
                    .and_then(Value::as_str);
                let new_uri = change
                    .get("newUri")
                    .or_else(|| change.get("uri"))
                    .and_then(Value::as_str);
                for (label, uri) in [("old", old_uri), ("new", new_uri)] {
                    if let Some(uri) = uri {
                        let Some(path) = uri_to_path(uri) else {
                            continue;
                        };
                        if !path_within_root(&path, root) {
                            return Err(format!(
                                "workspace edit {label} path is outside project root: {}",
                                path.display()
                            ));
                        }
                    }
                }
                match kind {
                    "create" => {
                        if let Some(path) = old_uri.and_then(uri_to_path) {
                            if let Some(parent) = path.parent() {
                                fs::create_dir_all(parent).map_err(|e| {
                                    format!("create dir {}: {}", parent.display(), e)
                                })?;
                            }
                            fs::write(&path, "")
                                .map_err(|e| format!("create {}: {}", path.display(), e))?;
                            resource_lines.push(format!("- {} (created)", path.display()));
                        }
                    }
                    "delete" => {
                        if let Some(path) = old_uri.and_then(uri_to_path) {
                            if path.exists() {
                                fs::remove_file(&path)
                                    .map_err(|e| format!("delete {}: {}", path.display(), e))?;
                                resource_lines.push(format!("- {} (deleted)", path.display()));
                            }
                        }
                    }
                    "rename" => {
                        if let (Some(from), Some(to)) =
                            (old_uri.and_then(uri_to_path), new_uri.and_then(uri_to_path))
                        {
                            if let Some(parent) = to.parent() {
                                fs::create_dir_all(parent).map_err(|e| {
                                    format!("create dir {}: {}", parent.display(), e)
                                })?;
                            }
                            fs::rename(&from, &to).map_err(|e| {
                                format!("rename {} -> {}: {}", from.display(), to.display(), e)
                            })?;
                            resource_lines.push(format!(
                                "- {} -> {} (renamed)",
                                from.display(),
                                to.display()
                            ));
                        }
                    }
                    _ => {}
                }
                continue;
            }
            let Some(uri) = change.pointer("/textDocument/uri").and_then(Value::as_str) else {
                continue;
            };
            let Some(path) = uri_to_path(uri) else {
                continue;
            };
            if !path_within_root(&path, root) {
                return Err(format!(
                    "workspace edit path is outside project root: {}",
                    path.display()
                ));
            }
            if let Some(arr) = change.get("edits").and_then(Value::as_array) {
                by_path.entry(path).or_default().extend(arr.iter().cloned());
            }
        }
    }
    if by_path.is_empty() && resource_lines.is_empty() {
        return Ok("(no text edits returned)".to_string());
    }
    let mut lines = resource_lines;
    let mut total = 0usize;
    for (path, edits) in by_path {
        let count = apply_text_edits_to_path(&path, &edits)?;
        total += count;
        lines.push(format!("- {} ({} edit(s))", path.display(), count));
    }
    if total == 0 && !lines.is_empty() {
        return Ok(format!("Applied workspace changes:\n{}", lines.join("\n")));
    }
    Ok(format!("Applied {} edit(s):\n{}", total, lines.join("\n")))
}

fn describe_workspace_edit(edit: &Value) -> String {
    let mut files: Vec<(String, usize)> = Vec::new();
    if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        for (uri, edits) in changes {
            let n = edits.as_array().map(|a| a.len()).unwrap_or(0);
            files.push((uri.clone(), n));
        }
    }
    if let Some(doc_changes) = edit.get("documentChanges").and_then(Value::as_array) {
        for change in doc_changes {
            if let Some(uri) = change.pointer("/textDocument/uri").and_then(Value::as_str) {
                let n = change
                    .get("edits")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                files.push((uri.to_string(), n));
            }
        }
    }
    if files.is_empty() {
        return "(no workspace edits)".to_string();
    }
    files
        .into_iter()
        .map(|(uri, n)| {
            format!(
                "- {} ({} edit(s))",
                uri_to_path(&uri)
                    .map(|p| p.display().to_string())
                    .unwrap_or(uri),
                n
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_signature_help(res: &Value) -> String {
    let Some(sigs) = res.get("signatures").and_then(Value::as_array) else {
        return "(No signature help available)".to_string();
    };
    if sigs.is_empty() {
        return "(No signature help available)".to_string();
    }
    let active = res
        .get("activeSignature")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let active_param = res
        .get("activeParameter")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    sigs.iter()
        .enumerate()
        .map(|(idx, sig)| {
            let label = sig.get("label").and_then(Value::as_str).unwrap_or("?");
            let mut out = format!("{}{}", if idx == active { "→ " } else { "  " }, label);
            if let Some(params) = sig.get("parameters").and_then(Value::as_array) {
                if let Some(ap) = active_param {
                    if let Some(p) = params.get(ap) {
                        if let Some(l) = p.get("label").and_then(Value::as_str) {
                            out.push_str(&format!("  [param: {}]", l));
                        }
                    }
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Executes Language Server Protocol operations: definition, references, hover, symbols, diagnostics, etc.
pub fn exec_lsp(ctx: &mut ToolContext, args: &Value) -> String {
    let op = get_str_alias(args, &["op", "action", "mode"]).to_ascii_lowercase();
    let symbol = get_str_alias(args, &["symbol", "name", "query", "identifier"]);
    let raw_path = {
        let p = get_str_alias(args, &["path", "file", "dir"]);
        if p.is_empty() {
            "."
        } else {
            p
        }
    };

    let line_arg = args
        .get("line")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n as u32)
                .or_else(|| v.as_str().and_then(|s| s.parse::<u32>().ok()))
        })
        .unwrap_or(0);
    let col_arg = args
        .get("column")
        .or_else(|| args.get("col"))
        .and_then(|v| {
            v.as_u64()
                .map(|n| n as u32)
                .or_else(|| v.as_str().and_then(|s| s.parse::<u32>().ok()))
        });

    let target_path = normalize_path(&ctx.resolve_local_path(raw_path));
    if let Err(e) = ctx.enforce_path(raw_path, false, "inspect via LSP") {
        return e;
    }
    let workspace_root = normalize_path(&detect_workspace_root(&target_path));

    let ext = if target_path.is_file() {
        target_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_string()
    } else {
        detect_extension_from_project(&workspace_root)
            .unwrap_or("")
            .to_string()
    };

    let server_spec = get_server_spec_for_ext(&ext);
    let (server_cmd, server_args) = match server_spec {
        Some(spec) => (spec.command, spec.args),
        None => {
            return exec_lsp_heuristic_fallback(
                ctx,
                &op,
                raw_path,
                symbol,
                &ext,
                "unsupported extension",
            );
        }
    };

    let resolved_bin = match resolve_binary(&server_cmd) {
        Some(b) => b,
        None => {
            return exec_lsp_heuristic_fallback(
                ctx,
                &op,
                raw_path,
                symbol,
                &ext,
                &format!("binary '{}' not found on PATH", server_cmd),
            );
        }
    };

    let client = match get_or_spawn_client(&resolved_bin, &server_args, &workspace_root) {
        Ok(c) => c,
        Err(e) => {
            return exec_lsp_heuristic_fallback(
                ctx,
                &op,
                raw_path,
                symbol,
                &ext,
                &format!("failed to initialize server: {}", e),
            );
        }
    };

    // Special op: workspace_symbol
    if op == "workspace_symbol" || op == "workspace_symbols" {
        let query = if !symbol.is_empty() { symbol } else { raw_path };
        return match client.send_request(
            "workspace/symbol",
            json!({ "query": query }),
            Duration::from_secs(20),
        ) {
            Ok(res) => {
                let mut out = Vec::new();
                if let Some(items) = res.as_array() {
                    format_flat_symbols(items, &workspace_root, &mut out);
                }
                if out.is_empty() {
                    "(No matching workspace symbols found)".to_string()
                } else {
                    if out.len() > 100 {
                        let total = out.len();
                        out.truncate(100);
                        out.push(format!("[Showing first 100 of {} results]", total));
                    }
                    out.join("\n")
                }
            }
            Err(e) => format!("LSP error (workspace/symbol): {}", e),
        };
    }

    // Special case: definition or references with only symbol and no path or line
    let needs_symbol_resolution =
        (op == "definition" || op == "def" || op == "references" || op == "refs")
            && !symbol.is_empty()
            && (line_arg == 0 && (raw_path == "." || !target_path.is_file()));

    let (effective_path, effective_line, effective_col) = if needs_symbol_resolution {
        match client.send_request(
            "workspace/symbol",
            json!({ "query": symbol }),
            Duration::from_secs(20),
        ) {
            Ok(sym_res) => {
                let mut best_loc: Option<(PathBuf, u32, u32)> = None;
                if let Some(items) = sym_res.as_array() {
                    for it in items {
                        let name = it.get("name").and_then(|n| n.as_str()).unwrap_or("");
                        if let Some(loc) = it.get("location") {
                            let uri = loc.get("uri").and_then(|u| u.as_str()).unwrap_or("");
                            let range = loc.get("range");
                            let l = range
                                .and_then(|r| r.get("start"))
                                .and_then(|s| s.get("line"))
                                .and_then(|n| n.as_u64())
                                .unwrap_or(0) as u32;
                            let c = range
                                .and_then(|r| r.get("start"))
                                .and_then(|s| s.get("character"))
                                .and_then(|n| n.as_u64())
                                .unwrap_or(0) as u32;
                            if let Some(p) = uri_to_path(uri) {
                                if name == symbol {
                                    best_loc = Some((p, l + 1, c + 1));
                                    break;
                                } else if best_loc.is_none() {
                                    best_loc = Some((p, l + 1, c + 1));
                                }
                            }
                        }
                    }
                }
                match best_loc {
                    Some((p, l, c)) => (p, l, Some(c)),
                    None => (target_path.clone(), line_arg, col_arg),
                }
            }
            Err(_) => (target_path.clone(), line_arg, col_arg),
        }
    } else {
        (target_path.clone(), line_arg, col_arg)
    };
    let effective_path = normalize_path(&effective_path);
    if !effective_path.is_file() {
        return format!(
            "LSP error: target path '{}' is not a file. For workspace searches use op='workspace_symbol'.",
            effective_path.display()
        );
    }

    let uri = path_to_uri(&effective_path);
    if let Err(e) = client.ensure_document_open(&uri, &effective_path) {
        return format!("LSP error opening document: {}", e);
    }

    // Diagnostics operation
    if op == "diagnostics" || op == "diag" {
        let wait_sec = args
            .get("wait_sec")
            .or_else(|| args.get("timeout_sec"))
            .and_then(|v| v.as_u64())
            .unwrap_or(5)
            .min(15);
        let diags = wait_for_diagnostics(&client, &uri, Duration::from_secs(wait_sec));
        return format_diagnostics(&diags, &uri, &workspace_root);
    }

    // Document symbols
    if op == "symbols" || op == "document_symbols" {
        return match client.send_request(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri } }),
            Duration::from_secs(20),
        ) {
            Ok(res) => {
                let mut out = Vec::new();
                if let Some(items) = res.as_array() {
                    let is_hierarchical = items.iter().any(|it| it.get("children").is_some());
                    if is_hierarchical {
                        flatten_document_symbols(items, &uri, 0, &mut out);
                    } else {
                        format_flat_symbols(items, &workspace_root, &mut out);
                    }
                }
                if out.is_empty() {
                    "(No symbols found in file)".to_string()
                } else {
                    out.join("\n")
                }
            }
            Err(e) => format!("LSP error (documentSymbol): {}", e),
        };
    }

    // Position-based queries
    let content = match fs::read_to_string(&effective_path) {
        Ok(c) => c,
        Err(e) => return format!("LSP error reading file: {}", e),
    };

    let (lsp_line, lsp_char) =
        resolve_line_and_col(&content, effective_line, effective_col, symbol);
    let position_param = json!({
        "textDocument": { "uri": uri },
        "position": {
            "line": lsp_line,
            "character": lsp_char
        }
    });

    match op.as_str() {
        "definition" | "def" => {
            let start = Instant::now();
            let mut locs = Vec::new();
            let mut last_err = None;

            loop {
                match client.send_request(
                    "textDocument/definition",
                    position_param.clone(),
                    Duration::from_secs(20),
                ) {
                    Ok(res) => {
                        locs = parse_locations(&res);
                        if !locs.is_empty() {
                            last_err = None;
                            break;
                        }
                    }
                    Err(e) => {
                        if is_transient_lsp_error(&e) {
                            last_err = None;
                        } else {
                            last_err = Some(e);
                        }
                    }
                }

                let elapsed = start.elapsed();
                if elapsed >= Duration::from_secs(60) {
                    break;
                }
                // A permanent error or a settled empty answer ends the wait once indexing is done.
                if !client.is_indexing()
                    && (last_err.is_some() || elapsed >= Duration::from_secs(8))
                {
                    break;
                }
                thread::sleep(Duration::from_millis(500));
            }

            if let Some(e) = last_err {
                if locs.is_empty() {
                    return format!("LSP error (definition): {}", e);
                }
            }

            if locs.is_empty() && needs_symbol_resolution {
                format_location(
                    &path_to_uri(&effective_path),
                    effective_line.saturating_sub(1),
                    effective_col.unwrap_or(1).saturating_sub(1),
                    &workspace_root,
                )
            } else {
                format_location_results(&locs, &workspace_root, 100)
            }
        }
        "references" | "refs" => {
            let mut req_params = position_param;
            req_params["context"] = json!({ "includeDeclaration": true });
            let start = Instant::now();
            let mut locs = Vec::new();
            let mut last_err = None;

            loop {
                match client.send_request(
                    "textDocument/references",
                    req_params.clone(),
                    Duration::from_secs(20),
                ) {
                    Ok(res) => {
                        locs = parse_locations(&res);
                        if !locs.is_empty() {
                            last_err = None;
                            break;
                        }
                    }
                    Err(e) => {
                        if is_transient_lsp_error(&e) {
                            last_err = None;
                        } else {
                            last_err = Some(e);
                        }
                    }
                }

                let elapsed = start.elapsed();
                if elapsed >= Duration::from_secs(60) {
                    break;
                }
                // A permanent error or a settled empty answer ends the wait once indexing is done.
                if !client.is_indexing()
                    && (last_err.is_some() || elapsed >= Duration::from_secs(8))
                {
                    break;
                }
                thread::sleep(Duration::from_millis(500));
            }

            if let Some(e) = last_err {
                if locs.is_empty() {
                    return format!("LSP error (references): {}", e);
                }
            }

            format_location_results(&locs, &workspace_root, 100)
        }
        "hover" => {
            match client.send_request(
                "textDocument/hover",
                position_param,
                Duration::from_secs(20),
            ) {
                Ok(res) => format_hover_content(&res),
                Err(e) => format!("LSP error (hover): {}", e),
            }
        }
        "implementation" => {
            match client.send_request(
                "textDocument/implementation",
                position_param,
                Duration::from_secs(20),
            ) {
                Ok(res) => {
                    let locs = parse_locations(&res);
                    format_location_results(&locs, &workspace_root, 100)
                }
                Err(e) => format!("LSP error (implementation): {}", e),
            }
        }
        "type_definition" | "typedef" => {
            match client.send_request(
                "textDocument/typeDefinition",
                position_param,
                Duration::from_secs(20),
            ) {
                Ok(res) => {
                    let locs = parse_locations(&res);
                    format_location_results(&locs, &workspace_root, 100)
                }
                Err(e) => format!("LSP error (typeDefinition): {}", e),
            }
        }
        "signature_help" | "signature" => {
            match client.send_request(
                "textDocument/signatureHelp",
                position_param,
                Duration::from_secs(20),
            ) {
                Ok(res) => format_signature_help(&res),
                Err(e) => format!("LSP error (signatureHelp): {}", e),
            }
        }
        "code_actions" | "code_action" => {
            let mut params = position_param.clone();
            let range = json!({
                "start": params.pointer("/position").cloned().unwrap_or(json!({"line":0,"character":0})),
                "end": params.pointer("/position").cloned().unwrap_or(json!({"line":0,"character":0}))
            });
            params["range"] = range;
            params["context"] = json!({"diagnostics": []});
            match client.send_request("textDocument/codeAction", params, Duration::from_secs(20)) {
                Ok(res) => {
                    let Some(actions) = res.as_array() else {
                        return "(No code actions available)".to_string();
                    };
                    if actions.is_empty() {
                        return "(No code actions available)".to_string();
                    }
                    let apply = args.get("apply").and_then(Value::as_bool).unwrap_or(false);
                    if apply {
                        let idx = args
                            .get("action_index")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize;
                        let Some(mut action) = actions.get(idx).cloned() else {
                            return format!("LSP error: action_index {} out of range", idx);
                        };
                        if action.get("edit").is_none() && action.get("data").is_some() {
                            if let Ok(resolved) = client.send_request(
                                "codeAction/resolve",
                                action.clone(),
                                Duration::from_secs(20),
                            ) {
                                action = resolved;
                            }
                        }
                        if let Some(edit) = action.get("edit") {
                            return match apply_workspace_edit(edit, &workspace_root) {
                                Ok(msg) => format!(
                                    "Applied code action: {}\n{}",
                                    action.get("title").and_then(Value::as_str).unwrap_or("?"),
                                    msg
                                ),
                                Err(e) => format!("LSP error applying code action: {}", e),
                            };
                        }
                        if let Some(cmd) = action.get("command") {
                            let command = cmd.get("command").and_then(Value::as_str).unwrap_or("");
                            let arguments =
                                cmd.get("arguments").cloned().unwrap_or_else(|| json!([]));
                            if !command.is_empty() {
                                return match client.send_request(
                                    "workspace/executeCommand",
                                    json!({"command": command, "arguments": arguments}),
                                    Duration::from_secs(20),
                                ) {
                                    Ok(_) => format!(
                                        "Executed command for code action: {}",
                                        action.get("title").and_then(Value::as_str).unwrap_or("?")
                                    ),
                                    Err(e) => format!("LSP error executing command: {}", e),
                                };
                            }
                        }
                        return "LSP error: selected code action has no edit or command"
                            .to_string();
                    }
                    actions
                        .iter()
                        .enumerate()
                        .map(|(i, a)| {
                            format!(
                                "- [{}] {} ({}){}",
                                i,
                                a.get("title").and_then(Value::as_str).unwrap_or("?"),
                                a.get("kind").and_then(Value::as_str).unwrap_or("action"),
                                if a.get("isPreferred").and_then(Value::as_bool) == Some(true) {
                                    " ★"
                                } else {
                                    ""
                                }
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
                Err(e) => format!("LSP error (codeAction): {}", e),
            }
        }
        "formatting" | "format" => {
            let tab_size = args.get("tab_size").and_then(Value::as_u64).unwrap_or(4);
            let insert_spaces = args
                .get("insert_spaces")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            match client.send_request(
                "textDocument/formatting",
                json!({
                    "textDocument": {"uri": uri},
                    "options": {"tabSize": tab_size, "insertSpaces": insert_spaces}
                }),
                Duration::from_secs(20),
            ) {
                Ok(res) => {
                    let edits = res.as_array().cloned().unwrap_or_default();
                    if edits.is_empty() {
                        return format!("(No formatting edits for {})", effective_path.display());
                    }
                    let apply = args.get("apply").and_then(Value::as_bool).unwrap_or(true);
                    if apply {
                        match apply_text_edits_to_path(&effective_path, &edits) {
                            Ok(n) => {
                                format!("Formatted {} ({} edit(s))", effective_path.display(), n)
                            }
                            Err(e) => format!("LSP error applying formatting: {}", e),
                        }
                    } else {
                        format!(
                            "Formatting preview for {}: {} edit(s) (pass apply=true to write)",
                            effective_path.display(),
                            edits.len()
                        )
                    }
                }
                Err(e) => format!("LSP error (formatting): {}", e),
            }
        }
        "rename" => {
            let new_name = get_str_alias(args, &["new_name", "newName", "to"]);
            if new_name.trim().is_empty() {
                return "LSP error: op='rename' requires `new_name`.".to_string();
            }
            match client.send_request(
                "textDocument/rename",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": lsp_line, "character": lsp_char},
                    "newName": new_name.trim()
                }),
                Duration::from_secs(30),
            ) {
                Ok(res) => {
                    let apply = args.get("apply").and_then(Value::as_bool).unwrap_or(false);
                    if apply {
                        match apply_workspace_edit(&res, &workspace_root) {
                            Ok(msg) => format!("Applied rename to `{}`:\n{}", new_name, msg),
                            Err(e) => format!("LSP error applying rename: {}", e),
                        }
                    } else {
                        format!(
                            "Rename preview `{}` (pass apply=true to write):\n{}",
                            new_name,
                            describe_workspace_edit(&res)
                        )
                    }
                }
                Err(e) => format!("LSP error (rename): {}", e),
            }
        }
        _ => {
            format!(
                "Unknown LSP op '{}'. Supported ops: definition, references, hover, symbols, diagnostics, implementation, type_definition, workspace_symbol, signature_help, code_actions, formatting, rename.",
                op
            )
        }
    }
}

#[cfg(test)]
mod tests;
