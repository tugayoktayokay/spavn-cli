use super::*;

/// Encodes an LSP JSON-RPC message into Content-Length framed byte payload.
pub fn encode_lsp_message(val: &Value) -> Result<Vec<u8>, serde_json::Error> {
    let body = serde_json::to_vec(val)?;
    let mut msg = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    msg.extend_from_slice(&body);
    Ok(msg)
}

/// Decodes one complete LSP JSON-RPC message from a mutable byte buffer.
///
/// If a complete message is available, its payload is parsed as JSON, the consumed bytes
/// are removed from `buf`, and `Ok(Some(val))` is returned.
/// If `buf` contains partial data, `Ok(None)` is returned without mutating `buf`.
pub fn decode_lsp_message(buf: &mut Vec<u8>) -> Result<Option<Value>, String> {
    let (header_end, body_start) = if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
    {
        (pos, pos + 4)
    } else if let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
        (pos, pos + 2)
    } else {
        return Ok(None);
    };

    let header_str = match std::str::from_utf8(&buf[..header_end]) {
        Ok(s) => s,
        Err(e) => return Err(format!("Invalid UTF-8 in LSP headers: {}", e)),
    };

    let mut content_len: Option<usize> = None;
    for line in header_str.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            if let Ok(len) = rest.trim().parse::<usize>() {
                content_len = Some(len);
                break;
            }
        }
    }

    let len = match content_len {
        Some(l) => l,
        None => return Err("Missing Content-Length header in LSP message".to_string()),
    };

    if buf.len() < body_start + len {
        return Ok(None);
    }

    let body_bytes = &buf[body_start..body_start + len];
    let val: Value = match serde_json::from_slice(body_bytes) {
        Ok(v) => v,
        Err(e) => return Err(format!("Invalid JSON in LSP payload: {}", e)),
    };

    buf.drain(..body_start + len);
    Ok(Some(val))
}

/// Normalizes a filesystem path:
/// 1. Makes it absolute using `std::env::current_dir()` if relative.
/// 2. If the path or its parent exists on disk, uses `fs::canonicalize` to resolve symlinks and all `.` / `..`.
/// 3. Lexically eliminates any remaining `.` and `..` components.
pub fn normalize_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() || path.has_root() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };

    // First lexical pass to eliminate `.` and `..`
    let mut lexical = Vec::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                lexical.pop();
            }
            c => lexical.push(c),
        }
    }
    let lex_path: PathBuf = lexical.into_iter().collect();

    #[cfg(windows)]
    if lex_path.has_root() && !lex_path.is_absolute() {
        return lex_path;
    }

    if let Ok(canon) = fs::canonicalize(&lex_path) {
        return crate::guard::strip_windows_verbatim(canon);
    }

    // Walk up until an ancestor exists on disk and canonicalize it
    let mut cur = lex_path.as_path();
    let mut suffix = Vec::new();
    while let Some(parent) = cur.parent() {
        if let Some(file_name) = cur.file_name() {
            suffix.push(file_name);
        }
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut result = crate::guard::strip_windows_verbatim(canon_parent);
            for part in suffix.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        cur = parent;
    }

    lex_path
}

/// Converts an RFC-compliant `file://` URI to a normalized local filesystem path.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let stripped = uri.strip_prefix("file://")?;
    let path_str = stripped.strip_prefix("localhost").unwrap_or(stripped);
    let bytes = path_str.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(val) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                decoded.push(val);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let s = String::from_utf8(decoded).ok()?;
    #[cfg(windows)]
    let s = {
        let bytes = s.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            s[1..].to_string()
        } else {
            s
        }
    };
    Some(normalize_path(Path::new(&s)))
}

/// Converts a local filesystem path to an RFC-compliant `file://` URI after path normalization.
pub fn path_to_uri(path: &Path) -> String {
    let abs_path = normalize_path(path);
    let s_raw = abs_path.to_string_lossy().replace('\\', "/");
    let s = if s_raw.starts_with('/') {
        s_raw
    } else {
        format!("/{}", s_raw)
    };
    let mut encoded = String::from("file://");
    for b in s.as_bytes() {
        match *b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                encoded.push(*b as char);
            }
            byte => {
                use std::fmt::Write;
                let _ = write!(encoded, "%{:02X}", byte);
            }
        }
    }
    encoded
}

/// Normalizes an RFC-compliant `file://` URI by parsing to path, canonicalizing, and re-encoding.
pub fn normalize_uri(uri: &str) -> String {
    if let Some(path) = uri_to_path(uri) {
        path_to_uri(&path)
    } else {
        uri.to_string()
    }
}

/// Resolves a 0-based UTF-16 character offset for the first occurrence of `symbol` on `line_text`.
pub fn resolve_symbol_column(line_text: &str, symbol: &str) -> Option<u32> {
    if symbol.is_empty() {
        return None;
    }
    let byte_idx = line_text.find(symbol)?;
    let utf16_col = line_text[..byte_idx].encode_utf16().count() as u32;
    Some(utf16_col)
}

/// Resolves 0-based (line, character) position for LSP requests.
///
/// Accepts 1-based `line_1based`, optional 1-based `col_1based`, and `symbol`.
/// If column is missing, finds the first occurrence of `symbol` on that line.
/// If line is 0 and symbol is given, searches the entire file for the first match.
pub fn resolve_line_and_col(
    content: &str,
    line_1based: u32,
    col_1based: Option<u32>,
    symbol: &str,
) -> (u32, u32) {
    if line_1based > 0 {
        let lsp_line = line_1based - 1;
        if let Some(col) = col_1based {
            if col > 0 {
                return (lsp_line, col - 1);
            }
        }
        if !symbol.is_empty() {
            if let Some(line_str) = content.lines().nth(lsp_line as usize) {
                if let Some(utf16_col) = resolve_symbol_column(line_str, symbol) {
                    return (lsp_line, utf16_col);
                }
            }
            // Search nearby lines (+/- 5) in case of line shifts
            let total = content.lines().count();
            let start = lsp_line.saturating_sub(5) as usize;
            let end = (lsp_line as usize + 6).min(total);
            for (offset, line_str) in content.lines().enumerate().skip(start).take(end - start) {
                if let Some(utf16_col) = resolve_symbol_column(line_str, symbol) {
                    return (offset as u32, utf16_col);
                }
            }
        }
        return (lsp_line, 0);
    }

    if !symbol.is_empty() {
        for (idx, line_str) in content.lines().enumerate() {
            if let Some(utf16_col) = resolve_symbol_column(line_str, symbol) {
                return (idx as u32, utf16_col);
            }
        }
    }

    (0, 0)
}

/// Maps LSP SymbolKind integer to a readable string.
pub fn symbol_kind_name(kind: u64) -> &'static str {
    match kind {
        1 => "File",
        2 => "Module",
        3 => "Namespace",
        4 => "Package",
        5 => "Class",
        6 => "Method",
        7 => "Property",
        8 => "Field",
        9 => "Constructor",
        10 => "Enum",
        11 => "Interface",
        12 => "Function",
        13 => "Variable",
        14 => "Constant",
        15 => "String",
        16 => "Number",
        17 => "Boolean",
        18 => "Array",
        19 => "Object",
        20 => "Key",
        21 => "Null",
        22 => "EnumMember",
        23 => "Struct",
        24 => "Event",
        25 => "Operator",
        26 => "TypeParameter",
        _ => "Symbol",
    }
}

/// Specification for launching a language server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSpec {
    pub command: String,
    pub args: Vec<String>,
}

/// Returns the configured or default language server command for a given file extension.
pub fn get_server_spec_for_ext(ext: &str) -> Option<ServerSpec> {
    let cfg = load_user_config();
    if let Some(user_cmd) = cfg.lsp_servers.get(ext) {
        if !user_cmd.is_empty() {
            return Some(ServerSpec {
                command: user_cmd[0].clone(),
                args: user_cmd[1..].to_vec(),
            });
        }
    }

    match ext {
        "rs" => Some(ServerSpec {
            command: "rust-analyzer".to_string(),
            args: Vec::new(),
        }),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some(ServerSpec {
            command: "typescript-language-server".to_string(),
            args: vec!["--stdio".to_string()],
        }),
        "py" => Some(ServerSpec {
            command: "pyright-langserver".to_string(),
            args: vec!["--stdio".to_string()],
        }),
        "go" => Some(ServerSpec {
            command: "gopls".to_string(),
            args: Vec::new(),
        }),
        "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" => Some(ServerSpec {
            command: "clangd".to_string(),
            args: Vec::new(),
        }),
        _ => None,
    }
}

/// Infers the default programming language extension from project root marker files.
pub fn detect_extension_from_project(root: &Path) -> Option<&'static str> {
    if root.join("Cargo.toml").exists() {
        return Some("rs");
    }
    if root.join("tsconfig.json").exists() || root.join("package.json").exists() {
        return Some("ts");
    }
    if root.join("pyproject.toml").exists()
        || root.join("requirements.txt").exists()
        || root.join("setup.py").exists()
    {
        return Some("py");
    }
    if root.join("go.mod").exists() || root.join("go.work").exists() {
        return Some("go");
    }
    if root.join("CMakeLists.txt").exists() || root.join("compile_commands.json").exists() {
        return Some("cpp");
    }
    None
}

/// Discovers the workspace root directory by walking up from `start_path` looking for project markers.
pub fn detect_workspace_root(start_path: &Path) -> PathBuf {
    let norm = normalize_path(start_path);
    let mut cur = if norm.is_file() {
        norm.parent().unwrap_or(&norm).to_path_buf()
    } else {
        norm.clone()
    };

    for _ in 0..14 {
        if cur.join("Cargo.toml").is_file()
            || cur.join("tsconfig.json").is_file()
            || cur.join("package.json").is_file()
            || cur.join("pyproject.toml").is_file()
            || cur.join("go.mod").is_file()
            || cur.join("CMakeLists.txt").is_file()
            || cur.join(".git").exists()
        {
            return cur;
        }
        if let Some(parent) = cur.parent() {
            if parent == cur {
                break;
            }
            cur = parent.to_path_buf();
        } else {
            break;
        }
    }
    norm
}

/// Resolves executable binary on PATH or standard developer directories.
pub fn resolve_binary(bin: &str) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.is_absolute() && p.is_file() {
        return Some(p.to_path_buf());
    }
    if bin.contains('/') || bin.contains('\\') {
        if let Ok(can) = fs::canonicalize(p) {
            if can.is_file() {
                return Some(can);
            }
        }
    }
    if let Ok(paths) = std::env::var("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(bin);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let home = home_dir();
    let common_dirs = [
        home.join(".cargo").join("bin"),
        home.join(".local").join("bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
    ];
    for dir in &common_dirs {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Maps file extension or path to LSP languageId identifier.
pub(super) fn language_id_for_path(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    match ext {
        "rs" => "rust",
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "py" => "python",
        "go" => "go",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" => "cpp",
        _ => "plaintext",
    }
}
