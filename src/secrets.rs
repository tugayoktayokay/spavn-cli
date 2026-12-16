//! Secret vault and zero-leak tool I/O substitution (`$$SEC<N>$$` / `$$SEC:<NAME>$$`).
//!
//! Ported from OMP's `secrets/` architecture:
//! - Secrets registered via `/secrets` or environment import receive opaque placeholders
//!   (`$$SEC1$$`, `$$SEC2$$`, ... and optional named aliases `$$SEC:NAME$$`).
//! - Before tool execution, placeholders inside JSON tool arguments are substituted with
//!   the real secret values.
//! - After tool execution, any occurrence of a registered secret value (raw or standard
//!   base64-encoded for values >= 8 bytes) in the tool output is redacted back to its
//!   `$$SEC<N>$$` placeholder so raw secrets never enter the LLM context or session logs.

use serde_json::Value;
use std::sync::{LazyLock, Mutex};

const MIN_SECRET_LEN: usize = 4;

#[derive(Debug, Clone)]
pub struct SecretEntry {
    pub id: usize,
    pub name: Option<String>,
    value: String,
    b64_value: Option<String>,
}

impl SecretEntry {
    pub fn placeholder(&self) -> String {
        format!("$$SEC{}$$", self.id)
    }

    pub fn value_len(&self) -> usize {
        self.value.len()
    }
}

#[derive(Debug, Default)]
pub struct SecretVault {
    next_id: usize,
    entries: Vec<SecretEntry>,
}

impl SecretVault {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            entries: Vec::new(),
        }
    }

    /// Registers a secret and returns its `$$SEC<N>$$` placeholder.
    /// Rejects empty or very short (< 4 char) values to avoid noisy false redactions.
    pub fn register(&mut self, name: Option<&str>, value: &str) -> Result<String, String> {
        let trimmed_name = name
            .map(|n| n.trim().to_ascii_uppercase())
            .filter(|n| !n.is_empty());
        if value.len() < MIN_SECRET_LEN {
            return Err(format!(
                "Secret value must be at least {} characters.",
                MIN_SECRET_LEN
            ));
        }
        // Update existing entry if same name is re-registered.
        if let Some(ref key) = trimmed_name {
            if let Some(existing) = self
                .entries
                .iter_mut()
                .find(|e| e.name.as_deref() == Some(key.as_str()))
            {
                existing.value = value.to_string();
                existing.b64_value = if value.len() >= 8 {
                    Some(base64_encode(value.as_bytes()))
                } else {
                    None
                };
                return Ok(existing.placeholder());
            }
        }
        // Deduplicate by exact value if unnamed or already present.
        if let Some(existing) = self.entries.iter_mut().find(|e| e.value == value) {
            if existing.name.is_none() && trimmed_name.is_some() {
                existing.name = trimmed_name;
            }
            return Ok(existing.placeholder());
        }
        let id = self.next_id.max(1);
        self.next_id = id + 1;
        let b64_value = if value.len() >= 8 {
            Some(base64_encode(value.as_bytes()))
        } else {
            None
        };
        let entry = SecretEntry {
            id,
            name: trimmed_name,
            value: value.to_string(),
            b64_value,
        };
        let ph = entry.placeholder();
        self.entries.push(entry);
        Ok(ph)
    }

    pub fn remove(&mut self, key: &str) -> bool {
        let k = key.trim();
        let before = self.entries.len();
        let num_id = k
            .strip_prefix("$$SEC")
            .and_then(|s| s.strip_suffix("$$"))
            .unwrap_or(k)
            .parse::<usize>()
            .ok();
        let upper = k.to_ascii_uppercase();
        self.entries.retain(|e| {
            if let Some(id) = num_id {
                if e.id == id {
                    return false;
                }
            }
            if let Some(ref name) = e.name {
                if name == &upper {
                    return false;
                }
            }
            true
        });
        self.entries.len() < before
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn list(&self) -> Vec<(usize, Option<String>, usize)> {
        self.entries
            .iter()
            .map(|e| (e.id, e.name.clone(), e.value_len()))
            .collect()
    }

    /// Substitutes `$$SEC<N>$$` and `$$SEC:<NAME>$$` inside `s`.
    pub fn substitute_str(&self, s: &str) -> (String, usize) {
        if self.entries.is_empty() || !s.contains("$$SEC") {
            return (s.to_string(), 0);
        }
        let mut out = s.to_string();
        let mut count = 0usize;
        for e in &self.entries {
            let ph = e.placeholder();
            if out.contains(&ph) {
                count += out.matches(&ph).count();
                out = out.replace(&ph, &e.value);
            }
            if let Some(ref name) = e.name {
                let named = format!("$$SEC:{}$$", name);
                if out.contains(&named) {
                    count += out.matches(&named).count();
                    out = out.replace(&named, &e.value);
                }
            }
        }
        (out, count)
    }

    /// Recursively substitutes secret placeholders inside a JSON `Value`.
    pub fn substitute_value(&self, val: &mut Value) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        match val {
            Value::String(s) => {
                let (replaced, n) = self.substitute_str(s);
                if n > 0 {
                    *s = replaced;
                }
                n
            }
            Value::Array(items) => items.iter_mut().map(|v| self.substitute_value(v)).sum(),
            Value::Object(map) => map.values_mut().map(|v| self.substitute_value(v)).sum(),
            _ => 0,
        }
    }

    /// Redacts any registered secret value (raw or base64 for >=8 bytes) in `text` back to its
    /// opaque `$$SEC<N>$$` placeholder. Longest values are replaced first.
    pub fn redact_text(&self, text: &str) -> String {
        if self.entries.is_empty() || text.is_empty() {
            return text.to_string();
        }
        let mut ordered: Vec<&SecretEntry> = self.entries.iter().collect();
        ordered.sort_by_key(|e| std::cmp::Reverse(e.value.len()));
        let mut out = text.to_string();
        for e in ordered {
            let ph = e.placeholder();
            if out.contains(&e.value) {
                out = out.replace(&e.value, &ph);
            }
            if let Some(ref b64) = e.b64_value {
                if out.contains(b64.as_str()) {
                    out = out.replace(b64.as_str(), &ph);
                }
            }
        }
        out
    }
}

static GLOBAL_VAULT: LazyLock<Mutex<SecretVault>> =
    LazyLock::new(|| Mutex::new(SecretVault::new()));

pub fn has_secrets() -> bool {
    GLOBAL_VAULT.lock().map(|v| !v.is_empty()).unwrap_or(false)
}

pub fn register_secret(name: Option<&str>, value: &str) -> Result<String, String> {
    GLOBAL_VAULT
        .lock()
        .map_err(|_| "Secret vault lock poisoned.".to_string())?
        .register(name, value)
}

pub fn register_from_env(var_name: &str) -> Result<String, String> {
    let key = var_name.trim();
    if key.is_empty() {
        return Err("Missing environment variable name.".to_string());
    }
    let val =
        std::env::var(key).map_err(|_| format!("Environment variable `{key}` is not set."))?;
    register_secret(Some(key), &val)
}

pub fn remove_secret(key: &str) -> bool {
    GLOBAL_VAULT
        .lock()
        .map(|mut v| v.remove(key))
        .unwrap_or(false)
}

pub fn list_secrets() -> Vec<(usize, Option<String>, usize)> {
    GLOBAL_VAULT.lock().map(|v| v.list()).unwrap_or_default()
}

pub fn substitute_json_value(val: &mut Value) -> usize {
    GLOBAL_VAULT
        .lock()
        .map(|v| v.substitute_value(val))
        .unwrap_or(0)
}

pub fn redact_text(text: &str) -> String {
    GLOBAL_VAULT
        .lock()
        .map(|v| v.redact_text(text))
        .unwrap_or_else(|_| text.to_string())
}

/// Minimal standard Base64 encoder (avoids adding a base64 crate just for secret redaction).
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secret_vault_substitutes_and_redacts_raw_and_base64() {
        let mut vault = SecretVault::new();
        let ph = vault
            .register(Some("GITHUB_TOKEN"), "ghp_SuperSecretToken999")
            .unwrap();
        assert_eq!(ph, "$$SEC1$$");

        let mut args = json!({
            "command": "curl -H 'Authorization: Bearer $$SEC1$$' https://api.github.com",
            "nested": ["$$SEC:GITHUB_TOKEN$$"]
        });
        let count = vault.substitute_value(&mut args);
        assert_eq!(count, 2);
        assert!(args["command"]
            .as_str()
            .unwrap()
            .contains("ghp_SuperSecretToken999"));
        assert_eq!(args["nested"][0], "ghp_SuperSecretToken999");

        let b64 = base64_encode(b"ghp_SuperSecretToken999");
        let leaked = format!("echo raw=ghp_SuperSecretToken999 b64={} done", b64);
        let redacted = vault.redact_text(&leaked);
        assert!(!redacted.contains("ghp_SuperSecretToken999"));
        assert!(!redacted.contains(&b64));
        assert_eq!(redacted, "echo raw=$$SEC1$$ b64=$$SEC1$$ done");
    }

    #[test]
    fn secret_vault_rejects_short_values_and_supports_removal() {
        let mut vault = SecretVault::new();
        assert!(vault.register(Some("TINY"), "abc").is_err());
        let ph = vault.register(Some("API_KEY"), "sk-12345678").unwrap();
        assert_eq!(ph, "$$SEC1$$");
        assert_eq!(vault.list().len(), 1);
        assert!(vault.remove("API_KEY"));
        assert!(vault.is_empty());
    }
}
