use super::*;

/// Applies the minimal safe environment to a spawned stdio MCP child process.
///
/// Clears the inherited environment so exported API keys/secrets do not leak into
/// third-party MCP servers, while preserving `PATH`, `HOME`, and (on Windows) the
/// core OS/profile variables required by native binaries like OpenSSH (`ssh.exe`),
/// Winsock/DNS, and runtime loaders.
fn apply_mcp_child_env(cmd: &mut Command, inherited_path: &str, expanded_env: &[(String, String)]) {
    cmd.env_clear()
        .env("PATH", inherited_path)
        .env("HOME", crate::config::home_dir());
    #[cfg(windows)]
    {
        const WINDOWS_SAFE_ENV_KEYS: &[&str] = &[
            "SYSTEMROOT",
            "WINDIR",
            "SystemDrive",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
            "APPDATA",
            "LOCALAPPDATA",
            "ProgramData",
            "TEMP",
            "TMP",
            "USERNAME",
            "USERDOMAIN",
            "COMPUTERNAME",
            "COMSPEC",
            "OS",
        ];
        for key in WINDOWS_SAFE_ENV_KEYS {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
    }
    cmd.envs(expanded_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
}

/// Runs one JSON-RPC exchange against a stdio MCP server and formats the reply.
///
/// Split out of the `lsp` dispatcher so the transport can be exercised against a throwaway server
/// without going through `load_user_config()`, which would make the test mutate the user's real
/// `~/.spavn/config.json`.
pub(crate) fn call_stdio_mcp(
    server_name: &str,
    srv: &crate::config::McpServerConfig,
    tool_name: &str,
    mcp_args: &Value,
) -> String {
    let Some(cmd_bin) = &srv.command else {
        return format!("MCP server '{}' has no `command`.", server_name);
    };
    let expanded_bin = crate::config::expand_user_path(cmd_bin);
    let expanded_args: Vec<String> = srv
        .args
        .iter()
        .map(|a| {
            if a.starts_with("~/") {
                crate::config::expand_user_path(a).display().to_string()
            } else {
                a.clone()
            }
        })
        .collect();
    let mut cmd = Command::new(&expanded_bin);
    // The child used to inherit the whole environment, so a compromised or mispackaged
    // MCP server could read every API key the user has exported. Only PATH/HOME plus the
    // server's own configured values cross the boundary.
    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let expanded_env: Vec<(String, String)> = srv
        .env
        .iter()
        .map(|(k, v)| {
            let value = if v.starts_with("~/") {
                crate::config::expand_user_path(v).display().to_string()
            } else {
                v.clone()
            };
            (k.clone(), value)
        })
        .collect();
    cmd.args(&expanded_args);
    apply_mcp_child_env(&mut cmd, &inherited_path, &expanded_env);
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    detach_console(&mut cmd);
    drop_inherited_fds(&mut cmd);
    let Ok(mut child) = cmd.spawn() else {
        return format!(
            "MCP server '{}' failed to spawn `{}`; check the `command` in `mcpServers`",
            server_name,
            expanded_bin.display()
        );
    };
    let init_msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "spavn", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    let call_msg = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": if tool_name.is_empty() { "tools/list" } else { "tools/call" },
        "params": if tool_name.is_empty() {
            json!({})
        } else {
            json!({ "name": tool_name, "arguments": mcp_args })
        }
    });
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{}", init_msg);
        let _ = writeln!(
            stdin,
            "{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}}"
        );
        let _ = writeln!(stdin, "{}", call_msg);
    }
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(stdout);
            let mut last_json = String::new();
            // A single JSON-RPC line has no size bound on the wire; capping it here keeps a
            // chatty or hostile server from forcing a multi-megabyte parse per call.
            const MCP_LINE_CAP: usize = 32 * 1024 * 1024; // 32MB for high-res Computer Use screenshots
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.len() > MCP_LINE_CAP {
                    let _ = tx.send(format!(
                        "{{\"error\":\"MCP response line exceeded {} bytes\"}}",
                        MCP_LINE_CAP
                    ));
                    return;
                }
                if trimmed.starts_with('{') {
                    last_json = trimmed.to_string();
                    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                        if v.get("id").and_then(|id| id.as_i64()) == Some(2) {
                            let _ = tx.send(trimmed.to_string());
                            return;
                        }
                    }
                }
            }
            if !last_json.is_empty() {
                let _ = tx.send(last_json);
            }
        });
    }
    let received = rx.recv_timeout(std::time::Duration::from_secs(45)).ok();
    let _ = child.kill();
    let _ = child.wait();
    match received {
        Some(json_line) => format_mcp_jsonrpc_response(server_name, tool_name, &json_line),
        None => "(MCP server returned no response within 45s)".to_string(),
    }
}

pub(crate) fn format_mcp_jsonrpc_response(
    server_name: &str,
    tool_name: &str,
    raw_json: &str,
) -> String {
    let trimmed = raw_json.trim();
    let v: Value = if trimmed.starts_with('{') {
        match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => return raw_json.chars().take(12_000).collect(),
        }
    } else if let Some(sse_v) = trimmed
        .lines()
        .filter_map(|l| l.trim().strip_prefix("data:"))
        .find_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
    {
        sse_v
    } else {
        return raw_json.chars().take(12_000).collect();
    };
    if let Some(err) = v.get("error") {
        return format!("MCP error ({}/{}): {}", server_name, tool_name, err);
    }
    let Some(res) = v.get("result") else {
        return raw_json.chars().take(12_000).collect();
    };
    if let Some(tools_arr) = res.get("tools").and_then(|t| t.as_array()) {
        let mut lines = vec![format!(
            "MCP server `{}` tools ({}):",
            server_name,
            tools_arr.len()
        )];
        for t in tools_arr {
            let name = t.get("name").and_then(|n| n.as_str()).unwrap_or("?");
            let desc: String = t
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .chars()
                .take(180)
                .collect();
            lines.push(format!("- `{}`: {}", name, desc));
        }
        return lines.join("\n");
    }
    if let Some(content_arr) = res.get("content").and_then(|c| c.as_array()) {
        let mut out_parts = Vec::new();
        for (idx, item) in content_arr.iter().enumerate() {
            let item_type = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match item_type {
                "text" => {
                    if let Some(txt) = item.get("text").and_then(|t| t.as_str()) {
                        out_parts.push(txt.to_string());
                    }
                }
                "image" => {
                    if let Some(b64) = item.get("data").and_then(|d| d.as_str()) {
                        let raw_mime = item
                            .get("mimeType")
                            .and_then(|m| m.as_str())
                            .unwrap_or("image/png");
                        let mime: &'static str = match raw_mime {
                            "image/jpeg" | "image/jpg" => "image/jpeg",
                            "image/webp" => "image/webp",
                            "image/gif" => "image/gif",
                            _ => "image/png",
                        };
                        let approx_bytes = (b64.len() * 3) / 4;
                        let kb = approx_bytes as f64 / 1024.0;
                        let fname = format!("mcp-{}-{}-{}.png", server_name, tool_name, idx);
                        let vpath = std::env::temp_dir()
                            .join(&fname)
                            .to_string_lossy()
                            .into_owned();
                        let drag_img = crate::router::DraggedImage {
                            raw_span: vpath.clone(),
                            path: vpath.clone(),
                            filename: fname,
                            mime,
                            size_bytes: approx_bytes,
                            base64: b64.to_string(),
                        };
                        crate::hud::render_inline_image_preview(&drag_img);
                        crate::router::register_read_image(&vpath, drag_img);
                        out_parts.push(format!(
                            "[SPAVN Vision Image Loaded: {} ({}, {:.1} KB) — multimodal image attached to your visual context]",
                            vpath, mime, kb
                        ));
                    }
                }
                _ => {
                    out_parts.push(item.to_string());
                }
            }
        }
        if !out_parts.is_empty() {
            return cap_mcp_text(&out_parts.join("\n"), 16_000);
        }
    }
    cap_mcp_text(&res.to_string(), 12_000)
}

/// Bounds an MCP payload and says so, instead of silently losing the tail.
///
/// The stdio path has no transport-level body limit (the HTTP path inherits ureq's 10 MB), so a
/// chatty server could pour megabytes into the context window in one call.
pub(crate) fn cap_mcp_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let kept: String = text.chars().take(max_chars).collect();
    format!(
        "{}\n… (MCP response truncated: first {} of {} chars)",
        kept,
        max_chars,
        text.chars().count()
    )
}

/// Verbs an MCP tool may be assumed not to mutate on.
///
/// The gate used to be a deny-list (`send`, `write`, `delete`, …), which missed `commit`,
/// `move_file`, `push`, `checkout`, `evaluate` and `merge_pull_request`. Treating everything that
/// is not a known read verb as mutating fails closed instead. A server the user knows is
/// side-effect free can opt out with `"readOnly": true` in `mcpServers`.
pub(crate) const MCP_READ_VERBS: &[&str] = &[
    "capture_display",
    "describe",
    "fetch",
    "find",
    "get",
    "inspect",
    "list",
    "read",
    "resolve",
    "search",
    "terms",
    "think",
];

/// True when `server:tool` may have side effects and so needs the phase/approval gate.
pub(crate) fn is_mutating_mcp_tool(
    server_name: &str,
    tool_name: &str,
    server_is_read_only: bool,
) -> bool {
    if tool_name.trim().is_empty() || server_is_read_only {
        return false;
    }
    // A desktop-driving server mutates everything it touches, whatever its verbs are spelled
    // like; `readOnly: true` in the config is the only way to opt one out.
    if server_name.eq_ignore_ascii_case("sovereign") {
        return true;
    }
    let name = tool_name.to_ascii_lowercase();
    let name = name.strip_prefix("sovereign_").unwrap_or(&name);
    !MCP_READ_VERBS.iter().any(|verb| {
        name == *verb
            || name.starts_with(&format!("{}_", verb))
            || name.starts_with(&format!("{}-", verb))
    })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct DiscoveredMcpTool {
    pub qualified_name: String,
    /// Configured `mcpServers` key and the server's own tool name; `qualified_name` is a
    /// sanitized form and cannot be split back into these.
    pub server: String,
    pub remote_name: String,
    pub description: String,
    pub input_schema: Value,
    pub mutating: bool,
}

/// Servers exposing more tools than this stay behind `lsp op=mcp` instead of the schema: one
/// large server (200+ tools is common) would add tens of thousands of tokens to every request
/// and exceed provider tool-count limits (OpenAI caps a request at 128 tools).
pub(crate) const MCP_FIRST_CLASS_PER_SERVER: usize = 24;
/// Upper bound for all first-class MCP tools across servers.
pub(crate) const MCP_FIRST_CLASS_TOTAL: usize = 48;

pub(crate) fn sanitize_mcp_segment(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Parses a raw JSON-RPC `tools/list` reply (plain JSON or SSE) into first-class tool descriptors.
pub(crate) fn parse_mcp_tool_list_json(
    server_name: &str,
    server_is_read_only: bool,
    raw_json: &str,
) -> Vec<DiscoveredMcpTool> {
    let trimmed = raw_json.trim();
    let v: Value = if trimmed.starts_with('{') {
        match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        }
    } else if let Some(sse_v) = trimmed
        .lines()
        .filter_map(|l| l.trim().strip_prefix("data:"))
        .find_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
    {
        sse_v
    } else {
        return Vec::new();
    };
    let Some(tools) = v
        .pointer("/result/tools")
        .or_else(|| v.get("tools"))
        .and_then(|t| t.as_array())
    else {
        return Vec::new();
    };
    let srv_seg = sanitize_mcp_segment(server_name);
    let mut out = Vec::new();
    for t in tools {
        let Some(remote_name) = t.get("name").and_then(|n| n.as_str()) else {
            continue;
        };
        if remote_name.trim().is_empty() {
            continue;
        }
        let desc = t
            .get("description")
            .and_then(|d| d.as_str())
            .unwrap_or("")
            .trim();
        let input_schema = t
            .get("inputSchema")
            .filter(|s| s.is_object())
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        let tool_seg = sanitize_mcp_segment(remote_name);
        let qualified_name = format!("mcp__{}__{}", srv_seg, tool_seg);
        let mutating = is_mutating_mcp_tool(server_name, remote_name, server_is_read_only);
        out.push(DiscoveredMcpTool {
            qualified_name,
            server: server_name.to_string(),
            remote_name: remote_name.to_string(),
            description: if desc.is_empty() {
                format!("[MCP {}] {}", server_name, remote_name)
            } else {
                format!("[MCP {}] {}", server_name, desc)
            },
            input_schema,
            mutating,
        });
    }
    out
}

struct McpServerProbeResult {
    tools_raw: Option<String>,
    instructions: Option<String>,
}

pub(crate) fn extract_mcp_instructions_json(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let candidate = if trimmed.starts_with('{') {
        trimmed.to_string()
    } else {
        trimmed
            .lines()
            .filter_map(|l| l.trim().strip_prefix("data:"))
            .map(|d| d.trim())
            .find(|d| d.starts_with('{'))
            .unwrap_or("")
            .to_string()
    };
    if candidate.is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(&candidate).ok()?;
    let instr = v
        .get("result")
        .and_then(|r| r.get("instructions"))
        .and_then(|s| s.as_str())?
        .trim();
    if instr.is_empty() {
        return None;
    }
    const PER_SERVER_INSTRUCTION_CAP: usize = 1200;
    Some(instr.chars().take(PER_SERVER_INSTRUCTION_CAP).collect())
}

fn fetch_raw_mcp_probe(srv: &crate::config::McpServerConfig) -> McpServerProbeResult {
    if let Some(url) = &srv.url {
        let mut headers: Vec<(&str, &str)> =
            vec![("Accept", "application/json, text/event-stream")];
        for (k, v) in &srv.headers {
            headers.push((k.as_str(), v.as_str()));
        }
        let init_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "spavn", "version": env!("CARGO_PKG_VERSION") }
            }
        })
        .to_string();
        let req_body = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        })
        .to_string();
        let (instructions, tools_raw) = std::thread::scope(|s| {
            let init_handle = s.spawn(|| {
                crate::http::post_json(url, &init_body, &headers, 2)
                    .ok()
                    .and_then(|(status, body)| {
                        if (200..=299).contains(&status) {
                            extract_mcp_instructions_json(&body)
                        } else {
                            None
                        }
                    })
            });
            let list_handle = s.spawn(|| {
                crate::http::post_json(url, &req_body, &headers, 4)
                    .ok()
                    .and_then(|(status, body)| {
                        if (200..=299).contains(&status) {
                            Some(body)
                        } else {
                            None
                        }
                    })
            });
            (
                init_handle.join().ok().flatten(),
                list_handle.join().ok().flatten(),
            )
        });
        return McpServerProbeResult {
            tools_raw,
            instructions,
        };
    }
    let Some(cmd_bin) = srv.command.as_ref() else {
        return McpServerProbeResult {
            tools_raw: None,
            instructions: None,
        };
    };
    let expanded_bin = crate::config::expand_user_path(cmd_bin);
    let expanded_args: Vec<String> = srv
        .args
        .iter()
        .map(|a| {
            if a.starts_with("~/") {
                crate::config::expand_user_path(a).display().to_string()
            } else {
                a.clone()
            }
        })
        .collect();
    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let expanded_env: Vec<(String, String)> = srv
        .env
        .iter()
        .map(|(k, v)| {
            let value = if v.starts_with("~/") {
                crate::config::expand_user_path(v).display().to_string()
            } else {
                v.clone()
            };
            (k.clone(), value)
        })
        .collect();
    let mut cmd = Command::new(&expanded_bin);
    cmd.args(&expanded_args);
    apply_mcp_child_env(&mut cmd, &inherited_path, &expanded_env);
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    detach_console(&mut cmd);
    drop_inherited_fds(&mut cmd);
    let Ok(mut child) = cmd.spawn() else {
        return McpServerProbeResult {
            tools_raw: None,
            instructions: None,
        };
    };
    let init_msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "spavn", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    let list_msg = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} });
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{}", init_msg);
        let _ = writeln!(
            stdin,
            "{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}}"
        );
        let _ = writeln!(stdin, "{}", list_msg);
    }
    let (tx, rx) = std::sync::mpsc::channel::<McpServerProbeResult>();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(stdout);
            let mut instructions: Option<String> = None;
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.starts_with('{') {
                    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                        match v.get("id").and_then(|id| id.as_i64()) {
                            Some(1) => {
                                instructions = extract_mcp_instructions_json(trimmed);
                            }
                            Some(2) => {
                                let _ = tx.send(McpServerProbeResult {
                                    tools_raw: Some(trimmed.to_string()),
                                    instructions,
                                });
                                return;
                            }
                            _ => {}
                        }
                    }
                }
            }
            if instructions.is_some() {
                let _ = tx.send(McpServerProbeResult {
                    tools_raw: None,
                    instructions,
                });
            }
        });
    }
    let received = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap_or(McpServerProbeResult {
            tools_raw: None,
            instructions: None,
        });
    let _ = child.kill();
    let _ = child.wait();
    received
}

const MCP_DISCOVERY_TTL_SECS: u64 = 6 * 3600;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct McpDiscoveryCache {
    #[serde(default)]
    config_fingerprint: String,
    #[serde(default)]
    updated_at_epoch: u64,
    #[serde(default)]
    tools: Vec<DiscoveredMcpTool>,
    #[serde(default)]
    instructions: Vec<(String, String)>,
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn mcp_discovery_cache_path() -> std::path::PathBuf {
    crate::config::spavn_dir().join("mcp_discovery_cache.json")
}

pub(crate) fn mcp_servers_fingerprint(
    servers: &[(String, crate::config::McpServerConfig)],
) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    };
    for (name, srv) in servers {
        feed(name.as_bytes());
        feed(srv.command.as_deref().unwrap_or("").as_bytes());
        for arg in &srv.args {
            feed(arg.as_bytes());
        }
        feed(srv.url.as_deref().unwrap_or("").as_bytes());
        feed(if srv.read_only { b"ro:1" } else { b"ro:0" });
        let mut env_pairs: Vec<_> = srv.env.iter().collect();
        env_pairs.sort_by(|a, b| a.0.cmp(b.0));
        for (k, v) in env_pairs {
            feed(k.as_bytes());
            feed(v.as_bytes());
        }
        let mut header_pairs: Vec<_> = srv.headers.iter().collect();
        header_pairs.sort_by(|a, b| a.0.cmp(b.0));
        for (k, v) in header_pairs {
            feed(k.as_bytes());
            feed(v.as_bytes());
        }
    }
    format!("{:016x}", hash)
}

fn configured_mcp_servers_sorted() -> Vec<(String, crate::config::McpServerConfig)> {
    let cfg = crate::config::load_user_config();
    let mut servers: Vec<(String, crate::config::McpServerConfig)> = cfg
        .mcp_servers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    servers.sort_by(|a, b| a.0.cmp(&b.0));
    servers
}

fn read_mcp_disk_cache(
    path: &std::path::Path,
    expected_fp: &str,
    now_secs: u64,
) -> Option<(McpDiscoveryCache, bool)> {
    let raw = std::fs::read_to_string(path).ok()?;
    let cache: McpDiscoveryCache = serde_json::from_str(&raw).ok()?;
    if cache.config_fingerprint != expected_fp {
        return None;
    }
    let is_fresh = now_secs.saturating_sub(cache.updated_at_epoch) < MCP_DISCOVERY_TTL_SECS;
    Some((cache, is_fresh))
}

fn write_mcp_disk_cache(path: &std::path::Path, cache: &McpDiscoveryCache) {
    if let Ok(json) = serde_json::to_string_pretty(cache) {
        let _ = crate::config::write_atomic(path, &json);
    }
}

fn probe_all_mcp_servers(
    servers: &[(String, crate::config::McpServerConfig)],
    fp: String,
) -> McpDiscoveryCache {
    if servers.is_empty() {
        return McpDiscoveryCache {
            config_fingerprint: fp,
            updated_at_epoch: unix_now_secs(),
            tools: Vec::new(),
            instructions: Vec::new(),
        };
    }
    let per_server: Vec<(String, Vec<DiscoveredMcpTool>, Option<String>)> =
        std::thread::scope(|s| {
            let handles: Vec<_> = servers
                .iter()
                .map(|(name, srv)| {
                    s.spawn(move || {
                        let probe = fetch_raw_mcp_probe(srv);
                        let tools = probe
                            .tools_raw
                            .map(|raw| parse_mcp_tool_list_json(name, srv.read_only, &raw))
                            .unwrap_or_default();
                        (name.clone(), tools, probe.instructions)
                    })
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
    let mut all_tools = Vec::new();
    let mut all_instructions = Vec::new();
    for (name, tools, instr) in per_server {
        if let Some(text) = instr {
            all_instructions.push((name, text));
        }
        if tools.len() > MCP_FIRST_CLASS_PER_SERVER
            || all_tools.len() + tools.len() > MCP_FIRST_CLASS_TOTAL
        {
            continue;
        }
        all_tools.extend(tools);
    }
    McpDiscoveryCache {
        config_fingerprint: fp,
        updated_at_epoch: unix_now_secs(),
        tools: all_tools,
        instructions: all_instructions,
    }
}

struct McpRuntimeState {
    cache: Option<std::sync::Arc<McpDiscoveryCache>>,
    in_flight: bool,
}

fn mcp_runtime() -> &'static (std::sync::Mutex<McpRuntimeState>, std::sync::Condvar) {
    static STATE: std::sync::OnceLock<(std::sync::Mutex<McpRuntimeState>, std::sync::Condvar)> =
        std::sync::OnceLock::new();
    STATE.get_or_init(|| {
        (
            std::sync::Mutex::new(McpRuntimeState {
                cache: None,
                in_flight: false,
            }),
            std::sync::Condvar::new(),
        )
    })
}

fn spawn_background_mcp_refresh(force: bool) {
    if cfg!(test) {
        return;
    }
    let (lock, cvar) = mcp_runtime();
    {
        let mut st = match lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if st.in_flight || (!force && st.cache.is_some()) {
            return;
        }
        st.in_flight = true;
    }
    let _ = std::thread::Builder::new()
        .name("spavn-mcp-discover".to_string())
        .spawn(move || {
            let servers = configured_mcp_servers_sorted();
            let fp = mcp_servers_fingerprint(&servers);
            let probed = probe_all_mcp_servers(&servers, fp);
            // Avoid poisoning the disk cache when every configured server failed transiently.
            if servers.is_empty() || !probed.tools.is_empty() || !probed.instructions.is_empty() {
                write_mcp_disk_cache(&mcp_discovery_cache_path(), &probed);
            }
            let has_instructions = !probed.instructions.is_empty();
            let arc = std::sync::Arc::new(probed);
            {
                let mut st = match lock.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                st.cache = Some(arc);
                st.in_flight = false;
                cvar.notify_all();
            }
            if has_instructions {
                crate::memory::invalidate_system_prompt_cache();
            }
        });
}

fn load_or_hydrate_mcp_cache(blocking: bool) -> Option<std::sync::Arc<McpDiscoveryCache>> {
    if cfg!(test) {
        return None;
    }
    let (lock, cvar) = mcp_runtime();
    {
        let st = match lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(hit) = st.cache.as_ref() {
            return Some(std::sync::Arc::clone(hit));
        }
    }

    let servers = configured_mcp_servers_sorted();
    let fp = mcp_servers_fingerprint(&servers);
    if servers.is_empty() {
        let empty = std::sync::Arc::new(McpDiscoveryCache {
            config_fingerprint: fp,
            updated_at_epoch: unix_now_secs(),
            tools: Vec::new(),
            instructions: Vec::new(),
        });
        let mut st = match lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        st.cache = Some(std::sync::Arc::clone(&empty));
        return Some(empty);
    }

    // Fast path (<1ms): hydrate from disk cache if config fingerprint matches.
    if let Some((disk_cache, is_fresh)) =
        read_mcp_disk_cache(&mcp_discovery_cache_path(), &fp, unix_now_secs())
    {
        let arc = std::sync::Arc::new(disk_cache);
        {
            let mut st = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if st.cache.is_none() {
                st.cache = Some(std::sync::Arc::clone(&arc));
            }
        }
        if !is_fresh {
            spawn_background_mcp_refresh(true);
        }
        return Some(arc);
    }

    if !blocking {
        spawn_background_mcp_refresh(false);
        return None;
    }

    // Blocking path (first turn on cold cache): join in-flight probe or run once.
    let mut st = match lock.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    while st.in_flight && st.cache.is_none() {
        st = match cvar.wait(st) {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
    }
    if let Some(hit) = st.cache.as_ref() {
        return Some(std::sync::Arc::clone(hit));
    }
    st.in_flight = true;
    drop(st);

    let probed = probe_all_mcp_servers(&servers, fp);
    if !probed.tools.is_empty() || !probed.instructions.is_empty() {
        write_mcp_disk_cache(&mcp_discovery_cache_path(), &probed);
    }
    let arc = std::sync::Arc::new(probed);
    let mut st = match lock.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    st.cache = Some(std::sync::Arc::clone(&arc));
    st.in_flight = false;
    cvar.notify_all();
    Some(arc)
}

/// Non-blocking startup warmup: hydrates from disk cache if fresh, otherwise refreshes
/// configured MCP servers on a background thread so TUI startup never blocks.
pub fn spawn_background_mcp_discovery() {
    if cfg!(test) {
        return;
    }
    if load_or_hydrate_mcp_cache(false).is_none() {
        spawn_background_mcp_refresh(false);
    }
}

/// Clears in-memory and on-disk MCP discovery caches so `/reload` re-probes servers.
pub fn invalidate_mcp_discovery_cache() {
    let (lock, _) = mcp_runtime();
    if let Ok(mut st) = lock.lock() {
        st.cache = None;
    }
    let _ = std::fs::remove_file(mcp_discovery_cache_path());
    crate::tools::schema::invalidate_tool_schema_cache();
}

/// Non-blocking read of MCP instructions for startup system-prompt construction.
/// Returns disk/memory cached instructions in <1ms, or empty while background warmup runs.
pub(crate) fn try_cached_mcp_instructions() -> Vec<(String, String)> {
    load_or_hydrate_mcp_cache(false)
        .map(|c| c.instructions.clone())
        .unwrap_or_default()
}

/// First-class MCP tools for the schema, hydrated from disk cache (<1ms) or probed once.
///
/// Servers are probed in parallel (stdio 5s / HTTP 4s each), so cold discovery pays the slowest
/// server, not their sum. Oversized servers are skipped whole rather than truncated, so the model
/// never sees half a toolset. Skipped in tests so they never spawn the user's configured servers.
pub(crate) fn discover_configured_mcp_tools() -> Vec<DiscoveredMcpTool> {
    load_or_hydrate_mcp_cache(true)
        .map(|c| c.tools.clone())
        .unwrap_or_default()
}

/// Server-level `instructions` returned by configured MCP servers during `initialize`.
/// Waits for an in-flight background probe if cold cache is still warming up.
/// Empty in tests so unit tests never spawn configured servers.
pub(crate) fn discover_configured_mcp_instructions() -> Vec<(String, String)> {
    load_or_hydrate_mcp_cache(true)
        .map(|c| c.instructions.clone())
        .unwrap_or_default()
}

/// Runs a first-class `mcp__<server>__<tool>` call through the same phase/approval gates as
/// `lsp op=mcp`, using the real server and tool names recorded at discovery.
pub(crate) fn exec_mcp_direct(
    ctx: &mut ToolContext,
    qualified_name: &str,
    mcp_args: &Value,
) -> String {
    let Some(tool) = discover_configured_mcp_tools()
        .into_iter()
        .find(|t| t.qualified_name == qualified_name)
    else {
        return format!(
            "Unknown MCP tool '{}'. Use `lsp` with op='mcp' and server=<name> to list a server's tools.",
            qualified_name
        );
    };
    let wrapped = json!({
        "op": "mcp",
        "server": tool.server,
        "tool": tool.remote_name,
        "arguments": mcp_args
    });
    exec_lsp_and_mcp(ctx, &wrapped)
}

pub(crate) fn exec_lsp_and_mcp(ctx: &mut ToolContext, args: &Value) -> String {
    let op = get_str_alias(args, &["op", "action", "mode"]).to_ascii_lowercase();
    if op == "mcp" || !get_str_alias(args, &["server", "mcp_server"]).is_empty() {
        let server_name = get_str_alias(args, &["server", "mcp_server"]);
        let raw_tool_name = get_str_alias(args, &["tool", "name", "method"]);
        let tool_name = if server_name == "sovereign"
            && !raw_tool_name.is_empty()
            && !raw_tool_name.starts_with("sovereign_")
        {
            format!("sovereign_{}", raw_tool_name)
        } else {
            raw_tool_name.to_string()
        };
        let mcp_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let server_is_read_only = load_user_config()
            .mcp_servers
            .get(server_name)
            .map(|s| s.read_only)
            .unwrap_or(false);
        if is_mutating_mcp_tool(server_name, &tool_name, server_is_read_only) {
            if ctx.phase == crate::spavn_engine::AgentPhase::Plan {
                return format!(
                    "BLOCKED in PLAN phase: mutating MCP tool `{}:{}` is not allowed in read-only planning mode.",
                    server_name, tool_name
                );
            }
            if ctx.access == AccessMode::Safe {
                let preview = format!("{} {}", tool_name, mcp_args);
                if !prompt_user_approval(ctx, &format!("mcp:{}", server_name), &preview) {
                    return format!("User rejected MCP call: {}:{}", server_name, tool_name);
                }
            }
        }
        let cfg = crate::config::load_user_config();
        let Some(srv) = cfg.mcp_servers.get(server_name) else {
            let mut available: Vec<String> = cfg.mcp_servers.keys().cloned().collect();
            available.sort();
            return format!(
                "MCP server '{}' not found in ~/.spavn/config.json `mcpServers`. Configured servers: {:?}",
                server_name, available
            );
        };
        if let Some(url) = &srv.url {
            let req_body = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": if tool_name.is_empty() { "tools/list" } else { "tools/call" },
                "params": if tool_name.is_empty() {
                    json!({})
                } else {
                    json!({ "name": tool_name, "arguments": mcp_args })
                }
            });
            let mut headers: Vec<(&str, &str)> =
                vec![("Accept", "application/json, text/event-stream")];
            for (k, v) in &srv.headers {
                headers.push((k.as_str(), v.as_str()));
            }
            return match crate::http::post_json(url, &req_body.to_string(), &headers, 30) {
                Ok((status, body)) if (200..300).contains(&status) => {
                    format_mcp_jsonrpc_response(server_name, &tool_name, &body)
                }
                Ok((status, body)) => {
                    if status == 401
                        && body.contains("https://www.lazyweb.com/mcp/public")
                        && srv.headers.is_empty()
                    {
                        if let Ok((200..=299, pub_body)) = crate::http::post_json(
                            "https://www.lazyweb.com/mcp/public",
                            &req_body.to_string(),
                            &headers,
                            30,
                        ) {
                            return format_mcp_jsonrpc_response(server_name, &tool_name, &pub_body);
                        }
                    }
                    format!(
                        "MCP HTTP {} ({}): {}",
                        status,
                        server_name,
                        cap_mcp_text(body.trim(), 600)
                    )
                }
                Err(e) => format!("MCP HTTP error ({}): {}", server_name, e),
            };
        }
        if srv.command.is_some() {
            return call_stdio_mcp(server_name, srv, &tool_name, &mcp_args);
        }
        return format!(
            "MCP server '{}' has neither `command` nor `url`.",
            server_name
        );
    }

    crate::tools::lsp::exec_lsp(ctx, args)
}

#[cfg(test)]
mod tests {
    use super::extract_mcp_instructions_json;

    #[test]
    fn extract_mcp_instructions_handles_json_sse_empty_and_cap() {
        let plain = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","instructions":"  Always recall first.  "}}"#;
        assert_eq!(
            extract_mcp_instructions_json(plain).as_deref(),
            Some("Always recall first.")
        );

        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"instructions\":\"HTTP rule\"}}\n\n";
        assert_eq!(
            extract_mcp_instructions_json(sse).as_deref(),
            Some("HTTP rule")
        );

        let empty = r#"{"jsonrpc":"2.0","id":1,"result":{"instructions":"   "}}"#;
        assert_eq!(extract_mcp_instructions_json(empty), None);

        let long_text = "x".repeat(2000);
        let long_json = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"instructions":"{}"}}}}"#,
            long_text
        );
        let extracted = extract_mcp_instructions_json(&long_json).expect("capped string");
        assert_eq!(extracted.chars().count(), 1200);
    }

    #[test]
    fn mcp_disk_cache_respects_fingerprint_and_ttl() {
        use super::{
            mcp_servers_fingerprint, read_mcp_disk_cache, write_mcp_disk_cache, DiscoveredMcpTool,
            McpDiscoveryCache, MCP_DISCOVERY_TTL_SECS,
        };
        use crate::config::McpServerConfig;
        use std::collections::HashMap;

        let srv_a = McpServerConfig {
            command: Some("python3".to_string()),
            args: vec!["server.py".to_string()],
            env: HashMap::new(),
            headers: HashMap::new(),
            url: None,
            read_only: false,
        };
        let srv_b = McpServerConfig {
            command: Some("node".to_string()),
            args: vec!["server.js".to_string()],
            env: HashMap::new(),
            headers: HashMap::new(),
            url: None,
            read_only: false,
        };

        let fp_a1 = mcp_servers_fingerprint(&[("demo".to_string(), srv_a.clone())]);
        let fp_a2 = mcp_servers_fingerprint(&[("demo".to_string(), srv_a)]);
        let fp_b = mcp_servers_fingerprint(&[("demo".to_string(), srv_b)]);
        assert_eq!(fp_a1, fp_a2);
        assert_ne!(fp_a1, fp_b);

        let dir = std::env::temp_dir().join(format!("spavn-mcp-cache-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cache_path = dir.join("mcp_discovery_cache.json");

        let sample = McpDiscoveryCache {
            config_fingerprint: fp_a1.clone(),
            updated_at_epoch: 1_000_000,
            tools: vec![DiscoveredMcpTool {
                qualified_name: "mcp__demo__ping".to_string(),
                server: "demo".to_string(),
                remote_name: "ping".to_string(),
                description: "[MCP demo] ping".to_string(),
                input_schema: serde_json::json!({"type": "object"}),
                mutating: false,
            }],
            instructions: vec![("demo".to_string(), "Use ping first.".to_string())],
        };
        write_mcp_disk_cache(&cache_path, &sample);

        // Fresh hit with matching fingerprint
        let (loaded, fresh) =
            read_mcp_disk_cache(&cache_path, &fp_a1, 1_000_060).expect("cache hit");
        assert!(fresh);
        assert_eq!(loaded.tools.len(), 1);
        assert_eq!(loaded.instructions.len(), 1);

        // Stale hit past TTL
        let (_, stale_fresh) =
            read_mcp_disk_cache(&cache_path, &fp_a1, 1_000_000 + MCP_DISCOVERY_TTL_SECS + 10)
                .expect("stale cache still readable for SWR");
        assert!(!stale_fresh);

        // Config fingerprint mismatch invalidates cache
        assert!(read_mcp_disk_cache(&cache_path, &fp_b, 1_000_060).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
