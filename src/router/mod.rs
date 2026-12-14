pub mod anthropic;
pub mod openai;
pub mod vision;

pub use anthropic::stream_anthropic;
pub(crate) use openai::*;
pub use openai::{set_turn_reasoning_effort, stream_chat_completion, stream_openai};
pub(crate) use vision::*;
pub use vision::{
    base64_encode_bytes, collapse_pasted_image_paths, extract_dragged_images_info,
    register_read_image, DraggedImage,
};

use crate::config::{byok_catalog, load_user_config, resolve_api_key, ModelConfigEntry};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: ToolFunction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

impl ChatMessage {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            thought_signature: None,
            reasoning_content: None,
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            thought_signature: None,
            reasoning_content: None,
        }
    }

    pub fn tool_result(
        call_id: impl Into<String>,
        name: impl Into<String>,
        output: impl Into<String>,
    ) -> Self {
        Self {
            role: "tool".to_string(),
            content: Some(output.into()),
            tool_calls: None,
            tool_call_id: Some(call_id.into()),
            name: Some(name.into()),
            thought_signature: None,
            reasoning_content: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredLocalModel {
    pub id: String,
    pub loaded: bool,
    pub context_window: Option<usize>,
    pub spec_badge: String,
}

pub(crate) fn is_moe_model_id(lower: &str) -> bool {
    if lower.contains("moe")
        || lower.contains("mixtral")
        || lower.contains("deepseek-v2")
        || lower.contains("deepseek-v3")
        || lower.contains("glm-4.5-air")
        || lower.contains("glm-4.7-flash")
        || lower.contains("minimax")
        || lower.contains("kimi-k2")
        || lower.contains("qwen3-coder-next")
        || lower.contains("logics-swe")
        || lower.contains("tiel")
        || lower.contains("kat-coder")
        || lower.contains("xing")
        || lower.contains("apex")
        || lower.contains("lfm")
    {
        return true;
    }
    // Generic active-parameter MoE pattern: `-a<digits>b` or `-a<digits>.<digits>b` (e.g., `-a3b`, `-a22b`, `-a3.7b`)
    // or `<digits>x<digits>b` (e.g., `8x7b`, `8x22b`, `16x14b`)
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        if let Some(rest) = token.strip_prefix('a').and_then(|s| s.strip_suffix('b')) {
            if !rest.is_empty()
                && rest.chars().all(|c| c.is_ascii_digit() || c == '.')
                && rest.chars().any(|c| c.is_ascii_digit())
            {
                return true;
            }
        }
        if let Some((lhs, rhs)) = token.split_once('x') {
            if let Some(rhs_num) = rhs.strip_suffix('b') {
                if !lhs.is_empty()
                    && !rhs_num.is_empty()
                    && lhs.chars().all(|c| c.is_ascii_digit())
                    && rhs_num.chars().all(|c| c.is_ascii_digit() || c == '.')
                {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn infer_local_model_spec_badge(id: &str) -> String {
    let lower = id.to_ascii_lowercase();
    let quant = if lower.contains("q8") {
        "Q8"
    } else if lower.contains("q6") {
        "Q6"
    } else if lower.contains("q5") {
        "Q5"
    } else {
        "Q4"
    };
    let mut tags = vec![quant];
    if lower.contains("mtp") || lower.contains("cyber-tiel") || lower.contains("sage") {
        tags.push("MTP");
    }
    if is_moe_model_id(&lower) {
        tags.push("MoE");
    }
    if lower.contains("lfm") && quant != "Q6" {
        tags.push("Q6");
    }
    if lower.contains("qwopus") {
        tags.push("Flash");
    }
    if lower.contains("clover") {
        tags.push("BF16");
    }
    if lower.contains("sage") || lower.contains("vl") || lower.contains("vision") {
        tags.push("Vision");
    }
    tags.join("·")
}

pub(crate) static LOCAL_MODELS_CACHE: std::sync::Mutex<
    Option<(std::time::Instant, String, Vec<DiscoveredLocalModel>)>,
> = std::sync::Mutex::new(None);

/// A local server's model list, and whether the server itself produced it.
#[derive(Debug, Clone)]
pub enum LocalModels {
    /// The server answered (now, or within the in-memory cache window) with this list.
    Listed(Vec<DiscoveredLocalModel>),
    /// The server did not answer; this is the list it returned the last time it did, empty if
    /// it never has. An id missing from it proves nothing about the server.
    Unreachable(Vec<DiscoveredLocalModel>),
}

impl LocalModels {
    pub fn models(&self) -> &[DiscoveredLocalModel] {
        match self {
            LocalModels::Listed(m) | LocalModels::Unreachable(m) => m,
        }
    }

    pub fn into_models(self) -> Vec<DiscoveredLocalModel> {
        match self {
            LocalModels::Listed(m) | LocalModels::Unreachable(m) => m,
        }
    }
}

pub fn discover_local_models(discovery_url: &str, force_refresh: bool) -> LocalModels {
    if !force_refresh {
        if let Ok(guard) = LOCAL_MODELS_CACHE.lock() {
            if let Some((ts, url, list)) = &*guard {
                if url == discovery_url && ts.elapsed().as_secs() < 60 {
                    return LocalModels::Listed(list.clone());
                }
            }
        }
    }
    // A server that is restarting or swapping models (llama-swap) can fail this probe for a
    // few seconds. Answering "no local models" then routes a local model id to a cloud
    // provider, so the last list this server returned stands in until it answers again.
    let Some(models) = fetch_local_models(discovery_url) else {
        return LocalModels::Unreachable(last_known_local_models(discovery_url));
    };
    remember_local_models(discovery_url, &models);
    if let Ok(mut guard) = LOCAL_MODELS_CACHE.lock() {
        *guard = Some((
            std::time::Instant::now(),
            discovery_url.to_string(),
            models.clone(),
        ));
    }
    LocalModels::Listed(models)
}

fn last_local_models_path() -> std::path::PathBuf {
    crate::config::spavn_dir().join("local_models_last.json")
}

/// Persists the model list a local server returned, keyed by its discovery URL.
fn remember_local_models(discovery_url: &str, models: &[DiscoveredLocalModel]) {
    let entries: Vec<Value> = models
        .iter()
        .map(|m| serde_json::json!({ "id": m.id, "context_window": m.context_window }))
        .collect();
    let doc = serde_json::json!({ "url": discovery_url, "models": entries });
    let _ = std::fs::write(last_local_models_path(), doc.to_string());
}

/// The list `discovery_url` returned the last time it answered; empty if it never did.
fn last_known_local_models(discovery_url: &str) -> Vec<DiscoveredLocalModel> {
    let Ok(raw) = std::fs::read_to_string(last_local_models_path()) else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    if doc.get("url").and_then(|u| u.as_str()) != Some(discovery_url) {
        return Vec::new();
    }
    doc.get("models")
        .and_then(|m| m.as_array())
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m.get("id")?.as_str()?;
            Some(DiscoveredLocalModel {
                id: id.to_string(),
                loaded: false,
                context_window: m
                    .get("context_window")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                spec_badge: infer_local_model_spec_badge(id),
            })
        })
        .collect()
}

/// One live probe of a local server's model list; `None` when it did not answer with one.
fn fetch_local_models(discovery_url: &str) -> Option<Vec<DiscoveredLocalModel>> {
    let (_, body) = crate::http::get_text(discovery_url, &[], 5).ok()?;
    let val = serde_json::from_str::<Value>(&body).ok()?;
    let arr = val.get("data").and_then(|d| d.as_array())?;
    let mut models = Vec::new();
    for item in arr {
        let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let status = item
            .get("status")
            .and_then(|s| s.get("value"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let ctx_win = extract_discovered_context_window(item);
        models.push(DiscoveredLocalModel {
            id: id.to_string(),
            loaded: status == "loaded",
            context_window: ctx_win,
            spec_badge: infer_local_model_spec_badge(id),
        });
    }
    Some(models)
}

/// Reads the context window a local engine advertises for one `/v1/models` entry.
///
/// Vendors disagree on where the number lives: vLLM/LM Studio put `max_model_len`
/// or `context_length` at the top level, Ollama ships `n_ctx`, and llama-swap only
/// reports `context_length` once the model has actually been loaded — before that it
/// nests the served `-c` under `meta.n_ctx` / `meta.llamaswap.n_ctx`. Reading the
/// nested form matters: without it a 262K engine looks like 128K for the whole first
/// turn, so Spavn budgets (and compacts) against a window the model does not have.
pub(crate) fn extract_discovered_context_window(item: &Value) -> Option<usize> {
    let numeric = |v: Option<&Value>| v.and_then(Value::as_u64).filter(|n| *n > 0);
    let top = [
        "loaded_context_length",
        "max_model_len",
        "context_length",
        "max_context_length",
        "n_ctx",
    ]
    .iter()
    .find_map(|k| numeric(item.get(*k)));
    if top.is_some() {
        return top.map(|n| n as usize);
    }
    let meta = item.get("meta");
    let flat = meta.and_then(|m| m.get("n_ctx"));
    let nested = meta
        .and_then(|m| m.get("llamaswap"))
        .and_then(|m| m.get("n_ctx"));
    numeric(flat)
        .or_else(|| numeric(nested))
        .map(|n| n as usize)
}

pub fn derive_base_and_discovery_urls(raw_url: &str) -> (String, String) {
    let trimmed = raw_url.trim().trim_end_matches('/');
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{}", trimmed)
    };
    if let Some(base) = with_scheme.strip_suffix("/v1/models") {
        (format!("{}/v1", base), with_scheme)
    } else if let Some(base) = with_scheme.strip_suffix("/models") {
        (base.to_string(), with_scheme)
    } else if with_scheme.ends_with("/v1") {
        (with_scheme.clone(), format!("{}/models", with_scheme))
    } else {
        (
            format!("{}/v1", with_scheme),
            format!("{}/v1/models", with_scheme),
        )
    }
}

/// An actionable hint when `err` is macOS's Local Network privacy block rather than a down
/// server: `No route to host` (EHOSTUNREACH, os error 65) to a LAN/`.local` endpoint is what a
/// blocked program gets, while the same host answers Apple-signed tools such as `curl`. A CLI
/// inherits the grant of the terminal that launched it, and a terminal that was updated while
/// its sessions stayed open (iTerm keeps them in a long-lived `iTermServer`) loses that grant
/// until it is fully quit, so the hint names both the setting and the restart.
pub fn local_network_block_hint(err: &str, base_url: &str) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    if !(err.contains("No route to host") || err.contains("os error 65")) {
        return None;
    }
    let no_scheme = base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base_url);
    let authority = no_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = host
        .rsplit_once(':')
        .filter(|(_, port)| port.parse::<u16>().is_ok())
        .map(|(h, _)| h)
        .unwrap_or(host)
        .trim_matches(['[', ']']);
    let on_lan = host.ends_with(".local")
        || match host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(v4)) => v4.is_private() || v4.is_link_local(),
            Ok(std::net::IpAddr::V6(v6)) => (v6.segments()[0] & 0xfe00) == 0xfc00,
            Err(_) => false,
        };
    on_lan.then(|| {
        crate::config::tr_en(
            "macOS Yerel Ağ izni bu bağlantıyı engelliyor olabilir. Sistem Ayarları → Gizlilik ve Güvenlik → Yerel Ağ'da terminal uygulamanızın (iTerm, Terminal…) açık olduğunu kontrol edin; zaten açıksa terminalden Cmd+Q ile tamamen çıkıp yeniden açın (terminal güncellendikten sonra eski oturumlar bu izni kaybeder).",
            "macOS Local Network privacy is likely blocking this connection. Check that your terminal app (iTerm, Terminal…) is enabled under System Settings → Privacy & Security → Local Network; if it already is, fully quit the terminal (Cmd+Q) and reopen it (sessions that outlive a terminal update lose this permission).",
        )
        .to_string()
    })
}

fn local_tcp_port_reachable(url: &str, timeout_ms: u64) -> bool {
    let no_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = no_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let Some((host, port_str)) = host_port.rsplit_once(':') else {
        return true;
    };
    let Ok(port) = port_str.parse::<u16>() else {
        return true;
    };
    let clean_host = host.trim_matches(['[', ']']);
    let ip: std::net::IpAddr = if clean_host.eq_ignore_ascii_case("localhost") {
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else if let Ok(parsed) = clean_host.parse() {
        parsed
    } else {
        return true;
    };
    let addr = std::net::SocketAddr::new(ip, port);
    std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(timeout_ms))
        .is_ok()
}

pub fn probe_local_endpoints(
    configured_discovery_url: Option<&str>,
) -> Option<(String, String, Vec<DiscoveredLocalModel>)> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(u) = configured_discovery_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        candidates.push(u.to_string());
    }
    for std_url in [
        "http://127.0.0.1:11434/v1/models",
        "http://127.0.0.1:1234/v1/models",
        "http://127.0.0.1:8080/v1/models",
        "http://127.0.0.1:8000/v1/models",
        "http://127.0.0.1:4000/v1/models",
    ] {
        if !candidates.iter().any(|c| c.eq_ignore_ascii_case(std_url)) {
            candidates.push(std_url.to_string());
        }
    }
    for cand in candidates {
        if !local_tcp_port_reachable(&cand, 120) {
            continue;
        }
        let (base_url, disc_url) = derive_base_and_discovery_urls(&cand);
        let models = discover_local_models(&disc_url, true).into_models();
        if !models.is_empty() {
            return Some((base_url, disc_url, models));
        }
    }
    None
}

pub fn is_likely_chat_model_id(id: &str) -> bool {
    let low = id.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    let non_chat_markers = [
        "embedding",
        "tts-",
        "-tts",
        "whisper",
        "dall-e",
        "moderation",
        "babbage-002",
        "davinci-002",
        "rerank",
        "transcribe",
        "realtime-preview",
        "audio-preview",
        "canary-",
        "prompt-guard",
        "llama-guard",
    ];
    !non_chat_markers.iter().any(|m| low.contains(m))
}

/// Rejects catalog rows whose explicit `type`/`model_type`/`kind` advertises something other
/// than a chat model (OpenCode Zen lists `"type": "decision"` and `"type": "embedding"`).
/// Rows without the field are left to `is_likely_chat_model_id` name heuristics, so catalogs
/// that never advertise a type keep behaving exactly as before.
pub(crate) fn is_non_chat_catalog_item(item: &Value) -> bool {
    const NON_CHAT_TYPES: [&str; 16] = [
        "embedding",
        "embeddings",
        "rerank",
        "reranker",
        "reranking",
        "tts",
        "speech",
        "stt",
        "transcribe",
        "transcription",
        "audio",
        "image",
        "images",
        "moderation",
        "decision",
        "classifier",
    ];
    ["type", "model_type", "kind"]
        .iter()
        .filter_map(|field| item.get(*field).and_then(|v| v.as_str()))
        .map(|t| t.trim().to_ascii_lowercase())
        .any(|t| !t.is_empty() && NON_CHAT_TYPES.contains(&t.as_str()))
}

pub fn fetch_remote_models(
    base_url: &str,
    api_key: Option<&str>,
    timeout_secs: u64,
) -> Vec<String> {
    let raw_trimmed = base_url.trim().trim_end_matches('/');
    if raw_trimmed.is_empty() {
        return Vec::new();
    }
    let trimmed = raw_trimmed
        .strip_suffix("/chat/completions")
        .or_else(|| raw_trimmed.strip_suffix("/messages"))
        .unwrap_or(raw_trimmed)
        .trim_end_matches('/');
    if (trimmed.starts_with("http://127.0.0.1")
        || trimmed.starts_with("http://localhost")
        || trimmed.starts_with("http://[::1]"))
        && !local_tcp_port_reachable(trimmed, 150)
    {
        return Vec::new();
    }
    let primary_url = if trimmed.ends_with("/models") {
        trimmed.to_string()
    } else {
        format!("{}/models", trimmed)
    };
    let clean_key = api_key
        .map(str::trim)
        .filter(|k| !k.is_empty() && *k != "local");
    let is_anthropic = trimmed.to_ascii_lowercase().contains("anthropic.com");
    let auth_header = clean_key.map(|k| format!("Bearer {}", k));
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(k) = clean_key {
        if is_anthropic {
            headers.push(("x-api-key", k));
            headers.push(("anthropic-version", "2023-06-01"));
        } else if let Some(ref bearer) = auth_header {
            headers.push(("Authorization", bearer.as_str()));
        }
    }

    let parse_models_body = |body: &str| -> Vec<String> {
        let Ok(val) = serde_json::from_str::<Value>(body) else {
            return Vec::new();
        };
        let mut out: Vec<String> = Vec::new();
        if let Some(arr) = val.get("data").and_then(|d| d.as_array()) {
            for item in arr {
                if is_non_chat_catalog_item(item) {
                    continue;
                }
                if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                    let clean_id = id.trim().strip_prefix("models/").unwrap_or(id.trim());
                    if is_likely_chat_model_id(clean_id) && !out.iter().any(|x| x == clean_id) {
                        out.push(clean_id.to_string());
                    }
                }
            }
        } else if let Some(arr) = val.get("models").and_then(|d| d.as_array()) {
            for item in arr {
                if is_non_chat_catalog_item(item) {
                    continue;
                }
                let id_opt = item
                    .get("id")
                    .or_else(|| item.get("name"))
                    .or_else(|| item.get("model"))
                    .and_then(|v| v.as_str());
                if let Some(id) = id_opt {
                    let clean_id = id.trim().strip_prefix("models/").unwrap_or(id.trim());
                    if is_likely_chat_model_id(clean_id) && !out.iter().any(|x| x == clean_id) {
                        out.push(clean_id.to_string());
                    }
                }
            }
        }
        out
    };

    if let Ok((status, body)) = crate::http::get_text(&primary_url, &headers, timeout_secs) {
        if (200..300).contains(&status) {
            let parsed = parse_models_body(&body);
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }
    if !trimmed.ends_with("/v1") && !trimmed.contains("/v1/") && !trimmed.ends_with("/models") {
        let fallback_url = format!("{}/v1/models", trimmed);
        if let Ok((status, body)) = crate::http::get_text(&fallback_url, &headers, timeout_secs) {
            if (200..300).contains(&status) {
                let parsed = parse_models_body(&body);
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }
    }
    // Ollama native `/api/tags` fallback when `/v1/models` is unavailable
    if trimmed.contains(":11434") || trimmed.contains("ollama") {
        let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
        let tags_url = format!("{}/api/tags", root);
        if let Ok((status, body)) = crate::http::get_text(&tags_url, &headers, timeout_secs) {
            if (200..300).contains(&status) {
                let parsed = parse_models_body(&body);
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }
    }
    Vec::new()
}

/// True only when `base_url`'s host is strictly a loopback address (`127.0.0.1`, `localhost`, `[::1]`).
pub(crate) fn is_loopback_base_url(base_url: &str) -> bool {
    matches!(
        url_host(base_url).as_str(),
        "127.0.0.1" | "localhost" | "[::1]"
    )
}

/// Fetches rich `ModelConfigEntry` items (`id`, `display_name`/`name`, `context_window`)
/// from a configured `ProviderGroupConfig`'s `/v1/models` endpoint.
pub fn fetch_remote_model_entries(
    group: &crate::config::ProviderGroupConfig,
    timeout_secs: u64,
) -> Vec<ModelConfigEntry> {
    let raw_trimmed = group.base_url.trim().trim_end_matches('/');
    if raw_trimmed.is_empty() {
        return Vec::new();
    }
    let trimmed = raw_trimmed
        .strip_suffix("/chat/completions")
        .or_else(|| raw_trimmed.strip_suffix("/messages"))
        .unwrap_or(raw_trimmed)
        .trim_end_matches('/');
    if is_loopback_base_url(trimmed) && !local_tcp_port_reachable(trimmed, 150) {
        return Vec::new();
    }
    let primary_url = if trimmed.ends_with("/models") {
        trimmed.to_string()
    } else {
        format!("{}/models", trimmed)
    };
    let resolved_key = resolve_api_key(&group.api_key_env);
    let clean_key = resolved_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty() && *k != "local");
    let is_anthropic = group
        .protocol
        .as_deref()
        .is_some_and(|p| p.eq_ignore_ascii_case("anthropic"))
        || trimmed.to_ascii_lowercase().contains("anthropic.com");
    let auth_header = clean_key.map(|k| format!("Bearer {}", k));
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(k) = clean_key {
        if is_anthropic {
            headers.push(("x-api-key", k));
            headers.push(("anthropic-version", "2023-06-01"));
        } else if let Some(ref bearer) = auth_header {
            headers.push(("Authorization", bearer.as_str()));
        }
    }

    let parse_entries = |body: &str| -> Vec<ModelConfigEntry> {
        let Ok(val) = serde_json::from_str::<Value>(body) else {
            return Vec::new();
        };
        let Some(arr) = val
            .get("data")
            .and_then(|d| d.as_array())
            .or_else(|| val.get("models").and_then(|d| d.as_array()))
        else {
            return Vec::new();
        };
        let mut out: Vec<ModelConfigEntry> = Vec::new();
        for item in arr {
            if is_non_chat_catalog_item(item) {
                continue;
            }
            let Some(raw_id) = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            let clean_id = raw_id
                .trim()
                .strip_prefix("models/")
                .unwrap_or(raw_id.trim());
            let low = clean_id.to_ascii_lowercase();
            if clean_id.is_empty()
                || low.starts_with("tab_")
                || low.starts_with("chat_20")
                || !is_likely_chat_model_id(clean_id)
                || out
                    .iter()
                    .any(|x| x.model_id.eq_ignore_ascii_case(clean_id))
            {
                continue;
            }
            let label = item
                .get("display_name")
                .or_else(|| item.get("name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(clean_id)
                .to_string();
            let ctx = item
                .get("context_window")
                .or_else(|| item.get("max_input_tokens"))
                .or_else(|| item.get("context_length"))
                .or_else(|| item.get("limit").and_then(|l| l.get("context")))
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .filter(|&n| n >= 4096)
                .or(group.context_window);
            let ctx_tag = ctx
                .map(|n| {
                    if n >= 1_000_000 {
                        format!("{}M ctx", n / 1_000_000)
                    } else {
                        format!("{}K ctx", n / 1000)
                    }
                })
                .unwrap_or_else(|| "auto".to_string());
            let badge = if ctx.is_some() {
                format!("🌐 {}", ctx_tag)
            } else {
                "🌐 Live".to_string()
            };
            out.push(ModelConfigEntry {
                key: clean_id.to_string(),
                model_id: clean_id.to_string(),
                label,
                badge,
                desc: clean_id.to_string(),
                context_window: ctx,
            });
        }
        out
    };

    if let Ok((status, body)) = crate::http::get_text(&primary_url, &headers, timeout_secs) {
        if (200..300).contains(&status) {
            let parsed = parse_entries(&body);
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }
    if !trimmed.ends_with("/v1") && !trimmed.contains("/v1/") && !trimmed.ends_with("/models") {
        let fallback_url = format!("{}/v1/models", trimmed);
        if let Ok((status, body)) = crate::http::get_text(&fallback_url, &headers, timeout_secs) {
            if (200..300).contains(&status) {
                let parsed = parse_entries(&body);
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }
    }
    Vec::new()
}

/// Lower-cased ids of every provider currently declared in `config.json`.
fn live_provider_ids(cfg: &crate::config::SpavnUserConfig) -> std::collections::HashSet<String> {
    cfg.providers
        .iter()
        .map(|p| p.id.to_ascii_lowercase())
        .collect()
}

/// Drops cached `/v1/models` buckets whose provider id no longer exists in `config.json`
/// and returns how many buckets were removed.
///
/// Without this a decommissioned provider (e.g. a removed local proxy) keeps its models in
/// `~/.spavn/provider_models_cache.json` forever, so pickers still offer them and selecting
/// one resolves to an unrelated provider, surfacing as a raw `Upstream HTTP 404`.
pub(crate) fn prune_stale_provider_buckets(
    cache: &mut HashMap<String, Vec<ModelConfigEntry>>,
    live_ids: &std::collections::HashSet<String>,
) -> usize {
    let before = cache.len();
    cache.retain(|id, _| live_ids.contains(&id.to_ascii_lowercase()));
    before - cache.len()
}

/// Whether the discovery cache may be pruned against this live-provider set.
///
/// `load_user_config` falls back to an empty default (no providers) when `config.json` fails to
/// parse, so an empty set means "config unreadable", never "every provider was deleted".
fn pruning_is_safe(live: &std::collections::HashSet<String>) -> bool {
    !live.is_empty()
}

/// Prunes `provider_models_cache.json` buckets whose provider was deleted from
/// `config.json` and returns how many were removed. Writes only when something changed,
/// so it is cheap enough to run on every startup.
pub fn prune_stale_provider_cache(cfg: &crate::config::SpavnUserConfig) -> usize {
    let live = live_provider_ids(cfg);
    if !pruning_is_safe(&live) {
        return 0;
    }
    let mut cache = crate::config::load_auto_discovered_provider_entries();
    let removed = prune_stale_provider_buckets(&mut cache, &live);
    if removed > 0 {
        crate::config::save_auto_discovered_provider_entries(&cache);
    }
    removed
}

fn provider_probe_times() -> &'static Mutex<HashMap<String, std::time::Instant>> {
    static MAP: std::sync::OnceLock<Mutex<HashMap<String, std::time::Instant>>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Refreshes `~/.spavn/provider_models_cache.json` for providers with `"auto_discover": true`.
/// When `force == false`, skips network completely for each provider whose TTL has not elapsed.
pub fn refresh_auto_discover_providers(force: bool) -> usize {
    refresh_auto_discover_providers_inner(force, false)
}

/// Refreshes only loopback (`127.0.0.1`/`localhost`/`[::1]`) `auto_discover` providers
/// so interactive UI pickers stay instant without blocking on remote HTTP timeouts.
pub fn refresh_auto_discover_providers_loopback_only() -> usize {
    refresh_auto_discover_providers_inner(false, true)
}

fn refresh_auto_discover_providers_inner(force: bool, loopback_only: bool) -> usize {
    let cfg = load_user_config();
    let targets: Vec<_> = cfg
        .providers
        .iter()
        .filter(|p| {
            p.auto_discover
                && !p.base_url.trim().is_empty()
                && (!loopback_only || is_loopback_base_url(&p.base_url))
        })
        .cloned()
        .collect();
    if targets.is_empty() {
        return 0;
    }
    let cache_path = crate::config::provider_models_cache_path();
    let cache_age = std::fs::metadata(&cache_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok());
    let existing_cache = crate::config::load_auto_discovered_provider_entries();
    let mut merged = existing_cache.clone();
    let mut updated_models = 0usize;
    let mut changed = false;
    let mut probed_any = false;
    let live_ids = live_provider_ids(&cfg);
    if prune_stale_provider_buckets(&mut merged, &live_ids) > 0 {
        changed = true;
    }
    for group in &targets {
        let is_loopback = is_loopback_base_url(&group.base_url);
        let gid = group.id.to_ascii_lowercase();
        let ttl = std::time::Duration::from_secs(if is_loopback { 5 } else { 3600 });
        if !force && existing_cache.contains_key(&gid) {
            let mem_age = provider_probe_times()
                .lock()
                .ok()
                .and_then(|m| m.get(&gid).map(|t| t.elapsed()));
            let effective_age = mem_age.or(cache_age);
            if effective_age.is_some_and(|age| age < ttl) {
                continue;
            }
        }
        probed_any = true;
        if let Ok(mut map) = provider_probe_times().lock() {
            map.insert(gid.clone(), std::time::Instant::now());
        }
        let entries = fetch_remote_model_entries(group, if is_loopback { 2 } else { 4 });
        if !entries.is_empty() {
            updated_models += entries.len();
            let same = merged.get(&gid).is_some_and(|prev| {
                prev.len() == entries.len()
                    && prev.iter().zip(&entries).all(|(a, b)| {
                        a.model_id == b.model_id
                            && a.label == b.label
                            && a.badge == b.badge
                            && a.desc == b.desc
                            && a.context_window == b.context_window
                    })
            });
            if !same || force {
                merged.insert(gid, entries);
                changed = true;
            }
        }
    }
    if changed || (probed_any && !merged.is_empty()) {
        crate::config::save_auto_discovered_provider_entries(&merged);
    }
    updated_models
}

/// Zero-latency background discovery: returns immediately without spawning a thread
/// if no provider uses `auto_discover` or if `provider_models_cache.json` is < 1h old.
pub fn spawn_background_provider_discovery() {
    if std::env::var("SPAVN_UPDATE_CHECK").is_ok_and(|v| matches!(v.trim(), "0" | "false" | "off"))
    {
        return;
    }
    let cfg = load_user_config();
    let targets: Vec<String> = cfg
        .providers
        .iter()
        .filter(|p| p.auto_discover && !p.base_url.trim().is_empty())
        .map(|p| p.id.to_ascii_lowercase())
        .collect();
    if targets.is_empty() {
        return;
    }
    let cache_path = crate::config::provider_models_cache_path();
    let fresh = std::fs::metadata(&cache_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < std::time::Duration::from_secs(3600));
    let live_ids = live_provider_ids(&cfg);
    if fresh {
        let existing = crate::config::load_auto_discovered_provider_entries();
        let has_stale = existing
            .keys()
            .any(|id| !live_ids.contains(&id.to_ascii_lowercase()));
        if !has_stale && targets.iter().all(|id| existing.contains_key(id)) {
            return;
        }
    }
    let _ = std::thread::Builder::new()
        .name("spavn-model-discover".to_string())
        .spawn(|| {
            let _ = refresh_auto_discover_providers(false);
        });
}

/// Fetches `https://models.dev/api.json` (like OMP's `mapModelsDevToModels`) and caches
/// tool-capable chat models (`id`, `label`, `context_window`) per provider in `~/.spavn/models_dev_cache.json`.
pub fn sync_models_dev_catalog() -> usize {
    let Ok((status, body)) = crate::http::get_text("https://models.dev/api.json", &[], 6) else {
        return 0;
    };
    if !(200..300).contains(&status) {
        return 0;
    }
    let Ok(root) = serde_json::from_str::<Value>(&body) else {
        return 0;
    };
    let Some(obj) = root.as_object() else {
        return 0;
    };
    let provider_map = [
        ("anthropic", "anthropic"),
        ("openai", "openai"),
        ("google", "gemini"),
        ("openrouter", "openrouter"),
        ("deepseek", "deepseek"),
        ("zai", "zai"),
        ("zhipuai", "glm"),
        ("xai", "xai"),
        ("groq", "groq"),
        ("moonshotai", "moonshot"),
        ("minimax", "minimax"),
        ("cerebras", "cerebras"),
        ("fireworks-ai", "fireworks"),
        ("togetherai", "together"),
        ("sambanova", "sambanova"),
        ("siliconflow", "siliconflow"),
        ("deepinfra", "deepinfra"),
        ("mistral", "mistral"),
        ("nvidia", "nvidia"),
        ("huggingface", "huggingface"),
        ("baseten", "baseten"),
        ("novita-ai", "novita"),
        ("venice", "venice"),
        ("github-models", "microsoft-github"),
        ("opencode", "opencode-zen"),
    ];
    let mut cache: std::collections::HashMap<String, Vec<crate::config::ModelConfigEntry>> =
        std::collections::HashMap::new();
    let mut total_models = 0usize;
    for (src_id, dst_id) in provider_map {
        let Some(models_obj) = obj
            .get(src_id)
            .and_then(|p| p.get("models"))
            .and_then(|m| m.as_object())
        else {
            continue;
        };
        let mut entries: Vec<crate::config::ModelConfigEntry> = Vec::new();
        for (model_id, meta) in models_obj {
            if !is_likely_chat_model_id(model_id) {
                continue;
            }
            if meta.get("tool_call").and_then(|v| v.as_bool()) == Some(false) {
                continue;
            }
            let name = meta
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(model_id);
            let ctx = meta
                .get("limit")
                .and_then(|l| l.get("context"))
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let reasoning = meta
                .get("reasoning")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let badge = if reasoning {
                "🧠 Reasoning".to_string()
            } else {
                "🌐 Catalog".to_string()
            };
            entries.push(crate::config::ModelConfigEntry {
                key: format!("{}:{}", dst_id, model_id),
                model_id: model_id.clone(),
                label: name.to_string(),
                badge,
                desc: format!(
                    "{}{}",
                    name,
                    ctx.map(|c| format!(" · {}k ctx", c / 1000))
                        .unwrap_or_default()
                ),
                context_window: ctx,
            });
            total_models += 1;
        }
        if !entries.is_empty() {
            cache.insert(dst_id.to_string(), entries);
        }
    }
    if total_models > 0 {
        crate::config::save_models_dev_cache(&cache);
    }
    total_models
}

#[derive(Debug, Clone)]
pub struct ModelEndpoint {
    pub key: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub label: String,
    pub is_local_flag: bool,
    pub has_quota_pool: bool,
    pub configured_context_window: Option<usize>,
}

/// Bare host of a base URL, lowercased: scheme, userinfo, path and port removed.
///
/// `https://user@127.0.0.1:8080/v1` → `127.0.0.1`.
pub(crate) fn url_host(base_url: &str) -> String {
    let no_scheme = base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base_url);
    let authority = no_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        // IPv6 literal: keep the brackets so `[::1]` stays unambiguous.
        match rest.split_once(']') {
            Some((inner, _)) => return format!("[{}]", inner.to_lowercase()),
            None => host_port,
        }
    } else {
        host_port
            .split_once(':')
            .map(|(h, _)| h)
            .unwrap_or(host_port)
    };
    host.to_lowercase()
}

impl ModelEndpoint {
    /// True only when the endpoint really is on this machine (or an mDNS `.local` peer).
    ///
    /// This used to be a substring test over the whole URL, so `https://127.0.0.1.evil.com`
    /// or `https://localhost.attacker.net` reported *local*: the escaping logic, prompt
    /// trimming and cache hints would then treat a remote host as a local engine. The host
    /// is parsed out and compared exactly instead.
    pub fn is_local(&self) -> bool {
        if self.has_quota_pool {
            return false;
        }
        if !self.model.is_empty() {
            let k = self.model.to_lowercase();
            if k.contains("gemini")
                || k.contains("argon")
                || k.contains("carbon")
                || k.contains("neon")
                || k.contains("hydrogen")
                || k.contains("claude")
                || k.contains("opus")
                || k.contains("sonnet")
                || k.contains("haiku")
                || k.contains("fable")
                || k.contains("gpt-4")
                || k.contains("gpt-5")
                || k.contains("gpt-6")
                || k.contains("grok-")
                || k.contains("glm-5")
            {
                return false;
            }
        }
        if self.is_local_flag {
            return true;
        }
        // When resolved from a configured provider (`key` is non-empty), respect its
        // explicit `is_local: false` setting in `config.json` even if it runs a local proxy.
        if !self.key.is_empty() {
            return false;
        }
        let host = url_host(&self.base_url);
        host == "localhost"
            || host == "::1"
            || host == "[::1]"
            || host == "0.0.0.0"
            || host
                .parse::<std::net::Ipv4Addr>()
                .map(|ip| ip.is_loopback())
                .unwrap_or(false)
            || host.ends_with(".local")
    }
    /// True when the prompt should be trimmed: a local engine, or a fast/flash-tier
    /// model where every saved prefill token is latency the user feels.
    pub fn wants_compact_prompt(&self) -> bool {
        if self.is_local() {
            return true;
        }
        let cw = self.context_window_tokens();
        if cw >= 500_000 {
            return false;
        }
        let key = self.model.to_lowercase();
        key.contains("mini")
            || key.contains("haiku")
            || key.contains("small")
            || (key.contains("flash") && cw < 200_000)
    }

    /// True for strict free-tier endpoints where small token caps protect TPM/RPM quotas.
    pub fn is_free_tier(&self) -> bool {
        self.model.to_lowercase().contains("free") || self.key.to_lowercase().contains("free")
    }

    // Paid cloud models (including 1M Flash models) scale purely by their actual `context_window`.

    /// True when the endpoint speaks the native Anthropic Messages API
    /// (`/v1/messages`, `x-api-key`) rather than the OpenAI chat-completions
    /// protocol. Auto-detected from an `api.anthropic.com` base URL; the
    /// `SPAVN_FORCE_ANTHROPIC` env var overrides for custom Anthropic-protocol
    /// proxies whose host is not anthropic.com.
    pub fn is_anthropic(&self) -> bool {
        if std::env::var("SPAVN_FORCE_ANTHROPIC")
            .ok()
            .map(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false)
        {
            return true;
        }
        let base = self.base_url.trim_end_matches('/');
        if base.to_lowercase().contains("anthropic.com") {
            return true;
        }
        load_user_config().providers.iter().any(|p| {
            p.protocol.as_deref() == Some("anthropic") && p.base_url.trim_end_matches('/') == base
        })
    }

    pub fn is_smart_pool_proxy(&self) -> bool {
        !self.is_local() && self.has_quota_pool
    }

    /// True when the endpoint targets an Ollama server (`:11434`, `ollama` host/key).
    pub fn is_ollama(&self) -> bool {
        let base = self.base_url.to_lowercase();
        let key = self.key.to_lowercase();
        base.contains(":11434")
            || base.contains("ollama")
            || key.starts_with("ollama:")
            || key == "ollama"
    }

    pub fn context_window_tokens(&self) -> usize {
        if self.is_ollama() {
            if let Some(live) = cached_ollama_context_window(&self.base_url, &self.model) {
                if live > 0 {
                    return live;
                }
            }
        }
        if let Some(cw) = self.configured_context_window {
            if cw > 0 {
                return cw;
            }
        }
        if self.is_local() {
            let k = self.model.to_lowercase();
            if k.contains("256k") || k.contains("262k") {
                return 262_144;
            }
            if k.contains("32k") {
                return 32_768;
            }
            if k.contains("64k") {
                return 65_536;
            }
            if self.is_ollama() {
                return 32_768;
            }
            return 131_072;
        }
        let k = self.model.to_lowercase();
        if k.contains("gpt-6") || k.contains("gpt-5.6") || k.contains("gpt-5.5") {
            1_050_000
        } else if k.contains("gemini")
            || k.contains("argon")
            || k.contains("carbon")
            || k.contains("neon")
            || k.contains("hydrogen")
            || k.contains("gpt-4.1")
            || k.contains("deepseek-v4")
            || k.contains("deepseek-flash")
            || k.contains("glm-5.3")
            || k.contains("haiku-5")
            || ((k.contains("claude")
                || k.contains("opus")
                || k.contains("sonnet")
                || k.contains("fable"))
                && !k.contains("haiku"))
        {
            1_000_000
        } else if k.contains("gpt-5.4") {
            272_000
        } else if k.contains("grok-4") {
            256_000
        } else if k.contains("haiku")
            || k.contains("minimax")
            || k.contains("gpt-5")
            || k.contains("glm-5.1")
            || k.starts_with("o3")
            || k.starts_with("o4")
        {
            200_000
        } else {
            128_000
        }
    }

    /// Prompt budget SPAVN actually fills for this endpoint.
    ///
    /// A cloud window is real: the provider owns the GPUs. A local server only reports the `-c` it
    /// was started with, which says nothing about prefill speed or free RAM. Measured on the M3
    /// Pro reference box serving a 35 B MoE at 262 K: 54 398 prompt tokens cost 141 s of prefill
    /// (~385 tok/s) with the machine already swapping, so filling the advertised window turns
    /// every turn into minutes of silence and ends in a dead stream. Local fills are therefore
    /// capped at `localPromptBudget`; [`Self::context_window_tokens`] keeps reporting the
    /// advertised window so the HUD still shows the raw headroom.
    pub fn prompt_budget_tokens(&self) -> usize {
        let advertised = self.context_window_tokens();
        if !self.is_local() {
            return advertised;
        }
        clamp_local_prompt_budget(
            advertised,
            crate::config::load_user_config().local_prompt_budget,
        )
    }
}

/// Prompt budget applied to a local engine when `localPromptBudget` is unset.
///
/// Measured on an M3 Pro (36 GB) serving `Qwen4-35B-A3B` at 262 K: 54 398 prompt tokens took
/// 141 s of prefill with swap already in use. 64 K keeps a worst-case turn near two minutes of
/// prefill and leaves the KV cache room to grow instead of pushing the box into swap.
pub const DEFAULT_LOCAL_PROMPT_BUDGET_TOKENS: usize = 65_536;

/// Floor for `localPromptBudget`; below it compaction would leave no room for tool work.
pub const MIN_LOCAL_PROMPT_BUDGET_TOKENS: usize = 16_384;

/// Pure clamp behind [`ModelEndpoint::prompt_budget_tokens`].
///
/// `None` applies the default, `Some(0)` opts out and trusts the server, any other value is
/// honoured but never raised above the advertised window and never lowered below
/// [`MIN_LOCAL_PROMPT_BUDGET_TOKENS`].
pub(crate) fn clamp_local_prompt_budget(advertised: usize, configured: Option<usize>) -> usize {
    match configured {
        Some(0) => advertised,
        Some(budget) => advertised.min(budget.max(MIN_LOCAL_PROMPT_BUDGET_TOKENS)),
        None => advertised.min(DEFAULT_LOCAL_PROMPT_BUDGET_TOKENS),
    }
}

fn ollama_ctx_cache() -> &'static Mutex<HashMap<String, usize>> {
    static CACHE: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(not(test))]
fn ollama_probed_once() -> &'static Mutex<std::collections::HashSet<String>> {
    static SET: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

fn ollama_root_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    trimmed
        .strip_suffix("/v1")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_string()
}

pub(crate) fn parse_ollama_num_ctx(parameters: &str) -> Option<usize> {
    for line in parameters.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(k), Some(v)) = (parts.next(), parts.next()) {
            if k.eq_ignore_ascii_case("num_ctx") {
                if let Ok(n) = v.parse::<usize>() {
                    if n >= 512 {
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

pub(crate) fn parse_ollama_ps_context(body: &str, model: &str) -> Option<usize> {
    let root: Value = serde_json::from_str(body).ok()?;
    let models = root.get("models")?.as_array()?;
    let target = model.trim().to_lowercase();
    let target_base = target.split(':').next().unwrap_or(&target);
    for entry in models {
        let name = entry
            .get("name")
            .or_else(|| entry.get("model"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if name.is_empty() {
            continue;
        }
        let name_base = name.split(':').next().unwrap_or(&name);
        if name == target || (!target.contains(':') && name_base == target_base) {
            if let Some(ctx) = entry.get("context_length").and_then(|v| v.as_u64()) {
                if ctx >= 512 {
                    return Some(ctx as usize);
                }
            }
        }
    }
    None
}

#[cfg(not(test))]
fn probe_ollama_context_window(base_url: &str, model: &str) -> Option<usize> {
    let root = ollama_root_url(base_url);
    if root.is_empty() || model.trim().is_empty() {
        return None;
    }
    // 1. Prefer `/api/ps` — returns the actual KV cache context_length currently allocated in VRAM.
    let ps_url = format!("{}/api/ps", root);
    if let Ok((status, body)) = crate::http::get_text(&ps_url, &[], 1) {
        if (200..300).contains(&status) {
            if let Some(ctx) = parse_ollama_ps_context(&body, model) {
                return Some(ctx);
            }
        }
    }
    // 2. Fallback to `/api/show` — reads explicit `PARAMETER num_ctx` from the Modelfile if defined.
    let show_url = format!("{}/api/show", root);
    let payload = json!({ "model": model }).to_string();
    if let Ok((status, body)) = crate::http::post_json(&show_url, &payload, &[], 1) {
        if (200..300).contains(&status) {
            if let Ok(v) = serde_json::from_str::<Value>(&body) {
                if let Some(params) = v.get("parameters").and_then(|p| p.as_str()) {
                    if let Some(ctx) = parse_ollama_num_ctx(params) {
                        return Some(ctx);
                    }
                }
            }
        }
    }
    None
}

pub(crate) fn cached_ollama_context_window(base_url: &str, model: &str) -> Option<usize> {
    let key = format!(
        "{}|{}",
        ollama_root_url(base_url),
        model.trim().to_lowercase()
    );
    if let Ok(guard) = ollama_ctx_cache().lock() {
        if let Some(&ctx) = guard.get(&key) {
            return Some(ctx);
        }
    }
    #[cfg(not(test))]
    {
        let should_probe = ollama_probed_once()
            .lock()
            .map(|mut s| s.insert(key))
            .unwrap_or(false);
        if should_probe {
            refresh_ollama_context_window_async(base_url.to_string(), model.to_string());
        }
    }
    None
}

pub fn refresh_ollama_context_window_async(base_url: String, model: String) {
    #[cfg(test)]
    {
        let _ = (base_url, model);
    }
    #[cfg(not(test))]
    std::thread::spawn(move || {
        if let Some(ctx) = probe_ollama_context_window(&base_url, &model) {
            let key = format!(
                "{}|{}",
                ollama_root_url(&base_url),
                model.trim().to_lowercase()
            );
            if let Ok(mut guard) = ollama_ctx_cache().lock() {
                guard.insert(key, ctx);
            }
        }
    });
}

#[allow(dead_code)]
pub fn detect_active_local_model(discovery_url: &str) -> Option<String> {
    let local = discover_local_models(discovery_url, false);
    let list = local.models();
    if let Some(loaded) = list.iter().find(|m| m.loaded) {
        return Some(loaded.id.clone());
    }
    list.first().map(|m| m.id.clone())
}

pub fn resolve_endpoint(key: &str) -> ModelEndpoint {
    let cfg = load_user_config();
    let clean = key.trim();
    let lower = clean.to_lowercase();
    let has_user_quota_script = cfg.quota_quick_script.is_some();

    // 1. Explicit `local:<model_id>` prefix or `local` keyword
    if let Some(ref local_base) = cfg.local_base_url {
        if lower == "local" {
            let discovered = cfg
                .local_discovery_url
                .as_deref()
                .map(|u| discover_local_models(u, false).into_models())
                .unwrap_or_default();
            let chosen = discovered
                .iter()
                .find(|m| m.loaded)
                .or_else(|| discovered.first());
            let model_id = chosen
                .map(|m| m.id.clone())
                .unwrap_or_else(|| "local-model".to_string());
            let ctx_win = chosen.and_then(|m| m.context_window);
            return ModelEndpoint {
                key: model_id.clone(),
                label: format!("Local ({})", model_id),
                model: model_id,
                base_url: local_base.clone(),
                api_key: "local".to_string(),
                is_local_flag: true,
                has_quota_pool: false,
                configured_context_window: ctx_win,
            };
        }
        if let Some(stripped) = clean.strip_prefix("local:") {
            let discovered = cfg
                .local_discovery_url
                .as_deref()
                .map(|u| discover_local_models(u, false).into_models())
                .unwrap_or_default();
            let ctx_win = discovered
                .iter()
                .find(|m| m.id.eq_ignore_ascii_case(stripped))
                .and_then(|m| m.context_window);
            return ModelEndpoint {
                key: stripped.to_string(),
                label: format!("Local ({})", stripped),
                model: stripped.to_string(),
                base_url: local_base.clone(),
                api_key: "local".to_string(),
                is_local_flag: true,
                has_quota_pool: false,
                configured_context_window: ctx_win,
            };
        }
    }

    // 2. Check user-configured providers in ~/.spavn/config.json (plus cached auto_discover models)
    let user_providers = crate::config::effective_providers(&cfg);
    // If `provider_id:model_key` is explicitly passed, resolve inside that exact provider first.
    if let Some((prov_prefix, custom_model)) = clean.split_once(':') {
        for group in &user_providers {
            if group.id.eq_ignore_ascii_case(prov_prefix) {
                let group_has_pool =
                    !group.is_local && group.api_key_env.is_empty() && has_user_quota_script;
                let api_key =
                    resolve_api_key(&group.api_key_env).unwrap_or_else(|| "local".to_string());
                for m in &group.models {
                    if m.key.eq_ignore_ascii_case(custom_model)
                        || m.model_id.eq_ignore_ascii_case(custom_model)
                    {
                        return ModelEndpoint {
                            key: m.key.clone(),
                            model: m.model_id.clone(),
                            base_url: group.base_url.clone(),
                            api_key,
                            label: m.label.clone(),
                            is_local_flag: group.is_local,
                            has_quota_pool: group_has_pool,
                            configured_context_window: m.context_window.or(group.context_window),
                        };
                    }
                }
                return ModelEndpoint {
                    key: clean.to_string(),
                    model: custom_model.to_string(),
                    base_url: group.base_url.clone(),
                    api_key,
                    label: format!("{} ({})", custom_model, group.id),
                    is_local_flag: group.is_local,
                    has_quota_pool: group_has_pool,
                    configured_context_window: group.context_window,
                };
            }
        }
    }
    for match_by_key_only in [true, false] {
        for group in &user_providers {
            let group_has_pool =
                !group.is_local && group.api_key_env.is_empty() && has_user_quota_script;
            for m in &group.models {
                let matched = if match_by_key_only {
                    m.key.eq_ignore_ascii_case(clean)
                } else {
                    m.model_id.eq_ignore_ascii_case(clean)
                };
                if matched {
                    let api_key =
                        resolve_api_key(&group.api_key_env).unwrap_or_else(|| "local".to_string());
                    return ModelEndpoint {
                        key: m.key.clone(),
                        model: m.model_id.clone(),
                        base_url: group.base_url.clone(),
                        api_key,
                        label: m.label.clone(),
                        is_local_flag: group.is_local,
                        has_quota_pool: group_has_pool,
                        configured_context_window: m.context_window.or(group.context_window),
                    };
                }
            }
        }
    }

    // 3. Check built-in BYOK catalog providers (OpenAI, Anthropic, Gemini, DeepSeek, MiniMax, GLM, Groq, xAI, OpenRouter, Ollama)
    let catalog = byok_catalog(&cfg);
    if let Some((prov_prefix, custom_model)) = clean.split_once(':') {
        let prov_low = prov_prefix.to_ascii_lowercase();
        let canonical_prov = match prov_low.as_str() {
            "zen" | "opencode" => "opencode-zen",
            "github" | "copilot" => "microsoft-github",
            "google" => "gemini",
            "zhipu" | "zhipu-coding-plan" => "glm",
            "lmstudio" => "lm-studio",
            "llamacpp" => "llama.cpp",
            other => other,
        };
        for group in &catalog {
            if group.id.eq_ignore_ascii_case(prov_prefix)
                || group.id.eq_ignore_ascii_case(canonical_prov)
            {
                let api_key =
                    resolve_api_key(&group.api_key_env).unwrap_or_else(|| "local".to_string());
                for m in &group.models {
                    if m.key.eq_ignore_ascii_case(custom_model)
                        || m.key.eq_ignore_ascii_case(clean)
                        || m.model_id.eq_ignore_ascii_case(custom_model)
                    {
                        return ModelEndpoint {
                            key: format!("{}:{}", group.id, m.key),
                            model: m.model_id.clone(),
                            base_url: group.base_url.clone(),
                            api_key,
                            label: m.label.clone(),
                            is_local_flag: group.is_local,
                            has_quota_pool: false,
                            configured_context_window: m.context_window.or(group.context_window),
                        };
                    }
                }
                return ModelEndpoint {
                    key: clean.to_string(),
                    model: custom_model.to_string(),
                    base_url: group.base_url.clone(),
                    api_key,
                    label: format!("{} ({})", custom_model, group.id),
                    is_local_flag: group.is_local,
                    has_quota_pool: false,
                    configured_context_window: group.context_window,
                };
            }
        }
    }
    for group in catalog {
        for m in &group.models {
            if m.key.eq_ignore_ascii_case(clean)
                || m.model_id.eq_ignore_ascii_case(clean)
                || group.id.eq_ignore_ascii_case(clean)
            {
                let api_key =
                    resolve_api_key(&group.api_key_env).unwrap_or_else(|| "local".to_string());
                return ModelEndpoint {
                    key: m.key.clone(),
                    model: m.model_id.clone(),
                    base_url: group.base_url.clone(),
                    api_key,
                    label: m.label.clone(),
                    is_local_flag: group.is_local,
                    has_quota_pool: false,
                    configured_context_window: m.context_window.or(group.context_window),
                };
            }
        }
    }
    if let Some((_, rhs)) = clean.split_once(':') {
        for group in &user_providers {
            let group_has_pool =
                !group.is_local && group.api_key_env.is_empty() && has_user_quota_script;
            for m in &group.models {
                if m.key.eq_ignore_ascii_case(rhs) || m.model_id.eq_ignore_ascii_case(rhs) {
                    let api_key =
                        resolve_api_key(&group.api_key_env).unwrap_or_else(|| "local".to_string());
                    return ModelEndpoint {
                        key: m.key.clone(),
                        model: m.model_id.clone(),
                        base_url: group.base_url.clone(),
                        api_key,
                        label: m.label.clone(),
                        is_local_flag: group.is_local,
                        has_quota_pool: group_has_pool,
                        configured_context_window: m.context_window.or(group.context_window),
                    };
                }
            }
        }
    }

    // 4. Dynamic Local Discovery match (any model ID present on the configured local server)
    let mut unreachable_local_base = None;
    if let (Some(local_base), Some(disc_url)) = (
        cfg.local_base_url.as_ref(),
        cfg.local_discovery_url.as_deref(),
    ) {
        let local = discover_local_models(disc_url, false);
        if let Some(found) = local
            .models()
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(clean))
        {
            return ModelEndpoint {
                key: found.id.clone(),
                label: format!("Local ({})", found.id),
                model: found.id.clone(),
                base_url: local_base.clone(),
                api_key: "local".to_string(),
                is_local_flag: true,
                has_quota_pool: false,
                configured_context_window: found.context_window,
            };
        }
        // Only a server never reached from this SPAVN_HOME gives no evidence either way. A
        // non-empty last-known list that lacks the key means the key is not a local model, and
        // an explicit `SPAVN_BASE_URL` is where unknown keys are meant to go.
        if matches!(&local, LocalModels::Unreachable(last) if last.is_empty())
            && std::env::var_os("SPAVN_BASE_URL").is_none()
        {
            unreachable_local_base = Some(local_base);
        }
    }

    // 4b. Lazy one-time auto-discovery if an unknown model is requested before cache exists
    if cfg.providers.iter().any(|p| p.auto_discover) && refresh_auto_discover_providers(false) > 0 {
        let refreshed = crate::config::effective_providers(&cfg);
        if let Some((prov_prefix, custom_model)) = clean.split_once(':') {
            for group in &refreshed {
                if group.id.eq_ignore_ascii_case(prov_prefix) {
                    let group_has_pool =
                        !group.is_local && group.api_key_env.is_empty() && has_user_quota_script;
                    for m in &group.models {
                        if m.key.eq_ignore_ascii_case(clean)
                            || m.key.eq_ignore_ascii_case(custom_model)
                            || m.model_id.eq_ignore_ascii_case(custom_model)
                        {
                            let api_key = resolve_api_key(&group.api_key_env)
                                .unwrap_or_else(|| "local".to_string());
                            return ModelEndpoint {
                                key: m.key.clone(),
                                model: m.model_id.clone(),
                                base_url: group.base_url.clone(),
                                api_key,
                                label: m.label.clone(),
                                is_local_flag: group.is_local,
                                has_quota_pool: group_has_pool,
                                configured_context_window: m
                                    .context_window
                                    .or(group.context_window),
                            };
                        }
                    }
                }
            }
        }
        for group in &refreshed {
            let group_has_pool =
                !group.is_local && group.api_key_env.is_empty() && has_user_quota_script;
            for m in &group.models {
                if m.key.eq_ignore_ascii_case(clean) || m.model_id.eq_ignore_ascii_case(clean) {
                    let api_key =
                        resolve_api_key(&group.api_key_env).unwrap_or_else(|| "local".to_string());
                    return ModelEndpoint {
                        key: m.key.clone(),
                        model: m.model_id.clone(),
                        base_url: group.base_url.clone(),
                        api_key,
                        label: m.label.clone(),
                        is_local_flag: group.is_local,
                        has_quota_pool: group_has_pool,
                        configured_context_window: m.context_window.or(group.context_window),
                    };
                }
            }
        }
    }

    // 4c. First contact: the local server did not answer (restarting, or llama-swap swapping a
    // model) and there is no last-known list to check the key against. With no configured or
    // catalog provider claiming it, it is a local id far more often than a cloud one, and the
    // fallback provider below would reject it with a misleading 404.
    if let Some(local_base) = unreachable_local_base {
        return ModelEndpoint {
            key: clean.to_string(),
            label: format!("Local ({})", clean),
            model: clean.to_string(),
            base_url: local_base.clone(),
            api_key: "local".to_string(),
            is_local_flag: true,
            has_quota_pool: false,
            configured_context_window: None,
        };
    }

    // 5. Fallback to first configured provider or environment base URL
    let fallback_group = user_providers.first();
    let fallback_base = fallback_group
        .map(|p| p.base_url.clone())
        .or_else(|| std::env::var("SPAVN_BASE_URL").ok())
        .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
    let fallback_key = std::env::var("SPAVN_API_KEY")
        .or_else(|_| std::env::var("OPENAI_API_KEY"))
        .unwrap_or_else(|_| "local".to_string());
    let fallback_is_local = fallback_group.map(|p| p.is_local).unwrap_or(false);
    let fallback_has_pool = fallback_group
        .map(|p| !p.is_local && p.api_key_env.is_empty() && has_user_quota_script)
        .unwrap_or(false);

    ModelEndpoint {
        key: clean.to_string(),
        model: clean.to_string(),
        base_url: fallback_base,
        api_key: fallback_key,
        label: clean.to_string(),
        is_local_flag: fallback_is_local,
        has_quota_pool: fallback_has_pool,
        configured_context_window: fallback_group.and_then(|p| p.context_window),
    }
}

/// Zero-network check: does `key` name a model/endpoint that is configured right now
/// (static `config.json`, auto-discovery cache, or built-in BYOK catalog)?
///
/// Used to reject a stale `~/.spavn/last_model`: a key whose provider disappeared would
/// otherwise be forwarded verbatim to whichever provider happens to be first in the list.
pub fn is_known_model_key(cfg: &crate::config::SpavnUserConfig, key: &str) -> bool {
    let clean = key.trim();
    if clean.is_empty() {
        return false;
    }
    let lower = clean.to_ascii_lowercase();
    if lower == "local" || lower.starts_with("local:") {
        return cfg.local_base_url.is_some();
    }
    let groups = crate::config::effective_providers(cfg);
    let catalog = byok_catalog(cfg);
    let models_named = |g: &crate::config::ProviderGroupConfig, name: &str| {
        g.models
            .iter()
            .any(|m| m.key.eq_ignore_ascii_case(name) || m.model_id.eq_ignore_ascii_case(name))
    };
    if let Some((prefix, model)) = clean.split_once(':') {
        let mut wanted = prefix.to_ascii_lowercase();
        if wanted == "zen" || wanted == "opencode" {
            wanted = "opencode-zen".to_string();
        }
        let hit = groups.iter().chain(catalog.iter()).any(|g| {
            g.id.eq_ignore_ascii_case(&wanted) && (g.models.is_empty() || models_named(g, model))
        });
        if hit {
            return true;
        }
    }
    groups
        .iter()
        .chain(catalog.iter())
        .any(|g| models_named(g, clean))
}

#[derive(Debug, Clone, Default)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

pub struct CompletionResult {
    pub message: ChatMessage,
    pub usage: TokenUsage,
    pub elapsed_ms: u128,
    pub ttft_ms: u128,
    pub finish_reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn no_route_to_a_lan_model_server_names_the_local_network_permission() {
        let err = "Upstream request failed: io: No route to host (os error 65)";
        for base in [
            "http://Macbook-M3.local:8000/v1",
            "http://192.168.0.205:8000/v1",
            "http://10.0.0.7:11434/v1",
        ] {
            assert!(local_network_block_hint(err, base).is_some(), "{base}");
        }
        assert!(local_network_block_hint(err, "https://api.example.com/v1").is_none());
        assert!(local_network_block_hint(
            "Upstream request failed: io: Connection refused (os error 61)",
            "http://192.168.0.205:8000/v1"
        )
        .is_none());
    }

    #[test]
    fn unreachable_local_server_keeps_its_last_known_models() {
        let home = std::env::temp_dir().join(format!("spavn-lastlocal-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&home);
        // Port 9 on loopback refuses connections: the server is "restarting".
        let url = "http://127.0.0.1:9/v1/models";
        crate::test_support::with_spavn_home(&home, || {
            assert!(last_known_local_models(url).is_empty());
            let seen = vec![DiscoveredLocalModel {
                id: "qwen4-35b-a3b".to_string(),
                loaded: true,
                context_window: Some(131072),
                spec_badge: String::new(),
            }];
            remember_local_models(url, &seen);
            let LocalModels::Unreachable(got) = discover_local_models(url, true) else {
                panic!("a refused connection must not count as an answer");
            };
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].id, "qwen4-35b-a3b");
            assert_eq!(got[0].context_window, Some(131072));
            // Another server's list never stands in for this one.
            assert!(
                discover_local_models("http://127.0.0.1:9/other/models", true)
                    .models()
                    .is_empty()
            );
        });
        let _ = std::fs::remove_dir_all(home);
    }

    /// A temp SPAVN_HOME whose config points the local server at `discovery_url`, with one
    /// placeholder cloud provider so `~/.omp/agent/models.yml` stays out of the test.
    fn with_local_server_home<R>(tag: &str, discovery_url: &str, f: impl FnOnce() -> R) -> R {
        let home = std::env::temp_dir().join(format!("spavn-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let (base, disc) = derive_base_and_discovery_urls(discovery_url);
        let cfg = json!({
            "local_base_url": base,
            "local_discovery_url": disc,
            "providers": [{
                "id": "placeholder-cloud",
                "title": "Placeholder",
                "base_url": "https://cloud.invalid/v1",
                "models": []
            }]
        });
        std::fs::write(home.join("config.json"), cfg.to_string()).unwrap();
        let out = crate::test_support::with_spavn_home(&home, f);
        let _ = std::fs::remove_dir_all(home);
        out
    }

    /// Runs `f` with `SPAVN_BASE_URL` set or cleared. Must be called inside the env lock
    /// (i.e. from within `with_local_server_home`), which is not re-entrant.
    fn with_base_url_env<R>(value: Option<&str>, f: impl FnOnce() -> R) -> R {
        let prev = std::env::var_os("SPAVN_BASE_URL");
        match value {
            Some(v) => std::env::set_var("SPAVN_BASE_URL", v),
            None => std::env::remove_var("SPAVN_BASE_URL"),
        }
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        match prev {
            Some(v) => std::env::set_var("SPAVN_BASE_URL", v),
            None => std::env::remove_var("SPAVN_BASE_URL"),
        }
        out.unwrap_or_else(|e| std::panic::resume_unwind(e))
    }

    #[test]
    fn unreachable_server_with_a_last_known_list_lacking_the_key_is_not_local() {
        let url = "http://127.0.0.1:9/v1/models";
        with_local_server_home("knownlocal", url, || {
            with_base_url_env(None, || {
                remember_local_models(
                    url,
                    &[DiscoveredLocalModel {
                        id: "qwen4-35b-a3b".to_string(),
                        loaded: false,
                        context_window: None,
                        spec_badge: String::new(),
                    }],
                );
                let known = resolve_endpoint("qwen4-35b-a3b");
                assert_eq!(known.base_url, "http://127.0.0.1:9/v1");
                assert!(known.is_local_flag);

                let other = resolve_endpoint("not-a-local-model");
                assert_eq!(other.base_url, "https://cloud.invalid/v1");
                assert!(!other.is_local_flag);
            });
        });
    }

    #[test]
    fn explicit_base_url_env_keeps_unknown_keys_off_the_unreachable_local_server() {
        with_local_server_home("envbaseurl", "http://127.0.0.1:9/v1/models", || {
            assert!(!last_local_models_path().exists());
            with_base_url_env(Some("https://custom.invalid/v1"), || {
                let ep = resolve_endpoint("qwen4-35b-a3b-first-contact");
                assert!(!ep.is_local_flag);
                assert_ne!(ep.base_url, "http://127.0.0.1:9/v1");
            });
        });
    }

    #[test]
    fn first_contact_with_an_unreachable_local_server_keeps_unknown_keys_local() {
        // No `local_models_last.json` yet and the server refuses connections (port 9).
        with_local_server_home("firstlocal", "http://127.0.0.1:9/v1/models", || {
            with_base_url_env(None, first_contact_assertions);
        });
    }

    fn first_contact_assertions() {
        {
            assert!(!last_local_models_path().exists());
            let ep = resolve_endpoint("qwen4-35b-a3b-first-contact");
            assert_eq!(ep.base_url, "http://127.0.0.1:9/v1");
            assert_eq!(ep.model, "qwen4-35b-a3b-first-contact");
            assert!(ep.is_local_flag);

            // A cloud key still goes to its provider while the local server is down.
            let cloud = resolve_endpoint("sonnet");
            assert_eq!(cloud.base_url, "https://api.anthropic.com/v1");
            assert!(!cloud.is_local_flag);
        }
    }

    #[test]
    fn a_key_the_answering_local_server_does_not_list_is_not_routed_local() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let body = r#"{"data":[{"id":"some-other-local-model"}]}"#;
            for mut conn in listener.incoming().flatten() {
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        let url = format!("http://127.0.0.1:{port}/v1/models");
        with_local_server_home("listedlocal", &url, || {
            let local_base = format!("http://127.0.0.1:{port}/v1");
            let listed = resolve_endpoint("some-other-local-model");
            assert_eq!(listed.base_url, local_base);
            assert!(listed.is_local_flag);

            let absent = resolve_endpoint("qwen4-35b-a3b-not-served");
            assert_ne!(absent.base_url, local_base);
            assert!(!absent.is_local_flag);
        });
    }

    #[test]
    fn infer_local_model_spec_badge_detects_all_moe_families_and_patterns() {
        for id in [
            "apex-35b-v1.0",
            "kat-coder-v2.5-dev",
            "lfm2.5-24b-a2b",
            "logics-swe-35b-a3b",
            "qwen3.8-35b-a3b",
            "tiel-coder-35b-a3b",
            "qwen3-235b-a22b-q4_k_m",
            "deepseek-r1-671b-a37b",
            "mixtral-8x22b-instruct",
            "glm-4.5-air-q4",
            "minimax-m2.5",
        ] {
            let badge = infer_local_model_spec_badge(id);
            assert!(
                badge.contains("MoE"),
                "expected MoE badge for `{id}`, got `{badge}`"
            );
        }

        for dense_id in [
            "arete-27b",
            "qwopus3.8-27b-coder-flash",
            "qwen2.5-coder-32b",
        ] {
            let badge = infer_local_model_spec_badge(dense_id);
            assert!(
                !badge.contains("MoE"),
                "dense model `{dense_id}` should not get MoE badge, got `{badge}`"
            );
        }
    }

    #[test]
    fn discovered_context_window_reads_llamaswap_nested_n_ctx() {
        // llama-swap before the model is loaded: only the nested form is present.
        let unloaded: Value = serde_json::from_str(
            r#"{"id":"qwen4-35b-a3b",
                "meta":{"llamaswap":{"backend":"llama.cpp","n_ctx":262144}},"status":{"value":"unloaded"}}"#,
        )
        .unwrap();
        assert_eq!(extract_discovered_context_window(&unloaded), Some(262_144));

        // Flat `meta.n_ctx` (newer llama-swap shape).
        let flat: Value = serde_json::from_str(
            r#"{"id":"m","meta":{"n_ctx":32768},"status":{"value":"unloaded"}}"#,
        )
        .unwrap();
        assert_eq!(extract_discovered_context_window(&flat), Some(32_768));

        // Top-level fields win over the nested hint, following the documented order
        // (`loaded_context_length` -> `max_model_len` -> `context_length` -> ...).
        let loaded: Value = serde_json::from_str(
            r#"{"id":"m","context_length":131072,"max_model_len":65536,"meta":{"n_ctx":4096}}"#,
        )
        .unwrap();
        assert_eq!(extract_discovered_context_window(&loaded), Some(65_536));

        // The nested hint is a fallback only: it must never override a loaded window.
        let nested_only: Value =
            serde_json::from_str(r#"{"id":"m","meta":{"n_ctx":262144}}"#).unwrap();
        assert_eq!(
            extract_discovered_context_window(&nested_only),
            Some(262_144)
        );

        // A zero / missing value must not be reported as a real window.
        let missing: Value = serde_json::from_str(r#"{"id":"m","n_ctx":0}"#).unwrap();
        assert_eq!(extract_discovered_context_window(&missing), None);
    }

    #[test]
    fn local_prompt_budget_caps_the_fill_but_not_the_advertised_window() {
        assert_eq!(
            clamp_local_prompt_budget(262_144, None),
            DEFAULT_LOCAL_PROMPT_BUDGET_TOKENS
        );
        // A window already smaller than the default is left alone, never raised.
        assert_eq!(clamp_local_prompt_budget(32_768, None), 32_768);
        // `0` means the operator trusts the server.
        assert_eq!(clamp_local_prompt_budget(262_144, Some(0)), 262_144);
        // An explicit budget is honoured in both directions, bounded by the advertised window.
        assert_eq!(clamp_local_prompt_budget(262_144, Some(131_072)), 131_072);
        assert_eq!(clamp_local_prompt_budget(131_072, Some(262_144)), 131_072);
        // Absurdly small values are raised to the floor so tool results still fit.
        assert_eq!(
            clamp_local_prompt_budget(262_144, Some(1)),
            MIN_LOCAL_PROMPT_BUDGET_TOKENS
        );
    }

    #[test]
    fn cloud_endpoints_fill_their_full_advertised_window() {
        let cloud = ModelEndpoint {
            key: String::new(),
            model: "claude-fable-5".to_string(),
            base_url: "https://api.anthropic.com".to_string(),
            api_key: "k".to_string(),
            label: "Claude".to_string(),
            is_local_flag: false,
            has_quota_pool: false,
            configured_context_window: Some(1_000_000),
        };
        assert_eq!(cloud.prompt_budget_tokens(), 1_000_000);
    }

    #[test]
    fn ollama_endpoint_defaults_to_safe_32k_context_window() {
        let ep = resolve_endpoint("ollama:qwen2.5-coder:32b");
        assert!(ep.is_ollama());
        assert_eq!(ep.context_window_tokens(), 32_768);
    }

    #[test]
    fn parse_ollama_ps_and_show_context_extracts_live_values() {
        let ps_json = r#"{
            "models": [
                {
                    "name": "qwen2.5-coder:32b",
                    "model": "qwen2.5-coder:32b",
                    "context_length": 16384
                }
            ]
        }"#;
        assert_eq!(
            parse_ollama_ps_context(ps_json, "qwen2.5-coder:32b"),
            Some(16_384)
        );
        assert_eq!(parse_ollama_ps_context(ps_json, "llama3:8b"), None);

        let show_params = "temperature 0.2\nnum_ctx 8192\nstop <|endoftext|>\n";
        assert_eq!(parse_ollama_num_ctx(show_params), Some(8_192));
        assert_eq!(parse_ollama_num_ctx("temperature 0.2\n"), None);
    }

    #[test]
    fn prune_stale_provider_buckets_drops_removed_providers() {
        let entry = |key: &str| ModelConfigEntry {
            key: key.to_string(),
            model_id: key.to_string(),
            label: key.to_string(),
            badge: String::new(),
            desc: String::new(),
            context_window: None,
        };
        let mut cache = HashMap::from([
            (
                "opencode-zen".to_string(),
                vec![entry("deepseek-v4.1-flash")],
            ),
            (
                "gemini-cloud".to_string(),
                vec![entry("gemini-4-neon-medium")],
            ),
        ]);
        let live = std::collections::HashSet::from(["opencode-zen".to_string()]);
        assert_eq!(prune_stale_provider_buckets(&mut cache, &live), 1);
        assert!(cache.contains_key("opencode-zen"));
        assert!(!cache.contains_key("gemini-cloud"));
        assert_eq!(prune_stale_provider_buckets(&mut cache, &live), 0);
    }

    #[test]
    fn pruning_never_runs_against_an_unreadable_config() {
        // A parse failure yields an empty provider list; pruning against it would wipe every
        // cached model row and the user's last selection.
        assert!(!pruning_is_safe(&std::collections::HashSet::new()));
        let one = std::collections::HashSet::from(["opencode-zen".to_string()]);
        assert!(pruning_is_safe(&one));
    }

    #[test]
    fn non_chat_catalog_types_are_rejected_but_untyped_rows_survive() {
        let item = |raw: &str| serde_json::from_str::<Value>(raw).unwrap();
        assert!(is_non_chat_catalog_item(&item(
            r#"{"id":"jev-1.14","type":"decision"}"#
        )));
        assert!(is_non_chat_catalog_item(&item(
            r#"{"id":"text-embedding-3-small","type":"embedding"}"#
        )));
        assert!(is_non_chat_catalog_item(&item(
            r#"{"id":"bge-m3","kind":" Reranker "}"#
        )));
        assert!(!is_non_chat_catalog_item(&item(
            r#"{"id":"deepseek-v4.1-flash","type":"chat"}"#
        )));
        assert!(!is_non_chat_catalog_item(&item(r#"{"id":"qwen4-max"}"#)));
    }

    #[test]
    fn is_loopback_base_url_rejects_substring_spoofs() {
        assert!(is_loopback_base_url("http://127.0.0.1:8080/v1"));
        assert!(is_loopback_base_url("https://localhost:3000/v1"));
        assert!(is_loopback_base_url("http://[::1]:11434/v1"));
        assert!(!is_loopback_base_url("https://localhost.example.com/v1"));
        assert!(!is_loopback_base_url("http://127.0.0.10:8080/v1"));
        assert!(!is_loopback_base_url("https://api.openai.com/v1"));
    }
}
