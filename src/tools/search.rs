use super::*;

/// Directory patterns that ripgrep must never descend into. Shared by `search` and `glob` so a
/// file-hunting call cannot accidentally walk a home directory into a multi-minute stall.
///
/// The leading `**/` is load-bearing: a bare `!target/**` is matched relative to the search root,
/// so it silently stops working the moment the caller passes an absolute path.
pub(crate) const RG_IGNORE_GLOBS: &[&str] = &[
    "!**/Library/**",
    "!**/Applications/**",
    "!**/Pictures/**",
    "!**/Movies/**",
    "!**/Music/**",
    "!**/*OneDrive*/**",
    "!**/.Trash/**",
    "!**/node_modules/**",
    "!**/target/**",
    "!**/.git/**",
    "!**/.cache/**",
    "!**/.cargo/**",
    "!**/.npm/**",
];

pub(crate) fn push_ignore_globs(cmd: &mut Command) {
    for pat in RG_IGNORE_GLOBS {
        cmd.args(["-g", pat]);
    }
}

/// Directory names skipped by the built-in Rust walker when `rg` is unavailable.
pub(crate) fn is_ignored_dir_name(name: &str, hidden: bool) -> bool {
    if !hidden && name.starts_with('.') {
        return true;
    }
    matches!(
        name,
        "Library"
            | "Applications"
            | "Pictures"
            | "Movies"
            | "Music"
            | ".Trash"
            | "node_modules"
            | "target"
            | ".git"
            | ".cache"
            | ".cargo"
            | ".npm"
            | "dist"
            | "build"
            | "Pods"
            | "__pycache__"
    ) || name.contains("OneDrive")
}

/// Matches a simple glob (`*`, `?`) against a single path segment or string.
pub(crate) fn wildcard_match_segment(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Expands `{a,b,c}` brace groups in a glob pattern (supports multiple and nested braces,
/// capped to prevent combinatorial explosion).
pub(crate) fn expand_glob_braces(pattern: &str) -> Vec<String> {
    const MAX_EXPANSIONS: usize = 64;
    fn expand_one(pat: &str, out: &mut Vec<String>) {
        if out.len() >= MAX_EXPANSIONS {
            return;
        }
        let bytes = pat.as_bytes();
        let mut open_idx = None;
        let mut depth = 0usize;
        let mut close_idx = None;
        let mut commas = Vec::new();
        for (i, &b) in bytes.iter().enumerate() {
            match b {
                b'{' => {
                    if depth == 0 {
                        open_idx = Some(i);
                    }
                    depth += 1;
                }
                b',' if depth == 1 => {
                    commas.push(i);
                }
                b'}' if depth > 0 => {
                    depth -= 1;
                    if depth == 0 {
                        close_idx = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let (Some(start), Some(end)) = (open_idx, close_idx) else {
            out.push(pat.to_string());
            return;
        };
        if commas.is_empty() {
            out.push(pat.to_string());
            return;
        }
        let prefix = &pat[..start];
        let suffix = &pat[end + 1..];
        let mut seg_start = start + 1;
        for c in commas.into_iter().chain(std::iter::once(end)) {
            let alt = &pat[seg_start..c];
            let combined = format!("{}{}{}", prefix, alt, suffix);
            expand_one(&combined, out);
            seg_start = c + 1;
            if out.len() >= MAX_EXPANSIONS {
                break;
            }
        }
    }
    let mut out = Vec::new();
    expand_one(pattern, &mut out);
    out
}

/// Matches a repository-relative path (forward-slash normalized) against a glob pattern
/// supporting `{a,b}` brace expansion, `**/`, `/**`, `*`, and `?`.
pub(crate) fn glob_pattern_matches(pattern: &str, rel_path: &str) -> bool {
    if pattern.contains('{') && pattern.contains('}') {
        let expanded = expand_glob_braces(pattern);
        if expanded.len() > 1 {
            return expanded
                .iter()
                .any(|p| glob_pattern_matches_single(p, rel_path));
        }
    }
    glob_pattern_matches_single(pattern, rel_path)
}

fn glob_pattern_matches_single(pattern: &str, rel_path: &str) -> bool {
    let pat = pattern.trim_start_matches("./");
    let rel = rel_path.trim_start_matches("./");
    let file_name = rel.rsplit('/').next().unwrap_or(rel);
    if let Some(tail) = pat.strip_prefix("**/") {
        if !tail.contains('/') {
            return wildcard_match_segment(tail, file_name);
        }
        if glob_pattern_matches_single(tail, rel) {
            return true;
        }
        for (idx, ch) in rel.char_indices() {
            if ch == '/' && glob_pattern_matches_single(tail, &rel[idx + 1..]) {
                return true;
            }
        }
        return false;
    }
    if !pat.contains('/') {
        return wildcard_match_segment(pat, file_name) || wildcard_match_segment(pat, rel);
    }
    let pat_segs: Vec<&str> = pat.split('/').collect();
    let rel_segs: Vec<&str> = rel.split('/').collect();
    fn match_segs(p: &[&str], r: &[&str]) -> bool {
        if p.is_empty() {
            return r.is_empty();
        }
        if p[0] == "**" {
            if match_segs(&p[1..], r) {
                return true;
            }
            return !r.is_empty() && match_segs(p, &r[1..]);
        }
        if r.is_empty() {
            return false;
        }
        wildcard_match_segment(p[0], r[0]) && match_segs(&p[1..], &r[1..])
    }
    match_segs(&pat_segs, &rel_segs)
}

/// Native zero-dependency Rust file globber used when `rg` is not installed on the host.
pub(crate) fn native_glob_fallback(
    root: &Path,
    pattern: &str,
    limit: usize,
    hidden: bool,
) -> String {
    let mut matches: Vec<String> = Vec::new();
    let mut hit_limit = false;
    #[allow(clippy::too_many_arguments)]
    fn walk(
        base: &Path,
        cur: &Path,
        depth: usize,
        pattern: &str,
        limit: usize,
        hidden: bool,
        out: &mut Vec<String>,
        hit_limit: &mut bool,
    ) {
        if depth > 12 || *hit_limit {
            return;
        }
        let Ok(rd) = fs::read_dir(cur) else {
            return;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if *hit_limit {
                return;
            }
            let fname = entry.file_name();
            let name = fname.to_string_lossy();
            let p = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                if is_ignored_dir_name(&name, hidden) {
                    continue;
                }
                walk(base, &p, depth + 1, pattern, limit, hidden, out, hit_limit);
            } else {
                if !hidden && name.starts_with('.') {
                    continue;
                }
                let rel = p
                    .strip_prefix(base)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                if glob_pattern_matches(pattern, &rel) {
                    if out.len() >= limit {
                        *hit_limit = true;
                        return;
                    }
                    out.push(p.to_string_lossy().to_string());
                }
            }
        }
    }
    if root.is_file() {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if glob_pattern_matches(pattern, &name) {
            matches.push(root.to_string_lossy().to_string());
        }
    } else {
        walk(
            root,
            root,
            0,
            pattern,
            limit,
            hidden,
            &mut matches,
            &mut hit_limit,
        );
    }
    if matches.is_empty() {
        return format!("(no files match `{}` in {})", pattern, root.display());
    }
    let mut out = matches.join("\n");
    if hit_limit {
        out.push_str(&format!(
            "\n[glob: limit {} reached — narrow the pattern or pass a higher `limit`]",
            limit
        ));
    }
    out
}

/// Simplifies common regex idioms (`\b`, `\s+`, `(fn|struct|...)\s+`) into literal search terms
/// when falling back to the built-in zero-dependency Rust scanner.
fn extract_native_search_terms(pattern: &str) -> Vec<String> {
    let mut p = pattern.replace("\\|", "|").replace("\\b", "");
    // Strip leading grouped keyword prefixes like `(fn|struct|...)\s+symbol` from `lsp` definition queries
    if let Some(idx) = p.find(")\\s+") {
        p = p[idx + 4..].to_string();
    } else if let Some(idx) = p.find(") ") {
        if p.starts_with('(') {
            p = p[idx + 2..].to_string();
        }
    }
    p = p.replace("\\s+", " ").replace("\\s*", "");
    p.split('|')
        .map(|s| {
            s.trim()
                .trim_start_matches('^')
                .trim_end_matches('$')
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// Native zero-dependency content search used when `rg` is not installed on the host.
/// Supports literal substrings, `|` / `\|` alternations, optional filename `glob`, and
/// `context` lines around matches, capping per-file matches at 10.
pub(crate) fn native_search_fallback(
    root: &Path,
    pattern: &str,
    file_glob: &str,
    context_lines: usize,
) -> String {
    let terms = extract_native_search_terms(pattern);
    if terms.is_empty() {
        return "(no matches)".to_string();
    }
    let mut results: Vec<String> = Vec::new();
    fn search_file(
        path: &Path,
        terms: &[String],
        file_glob: &str,
        ctx_n: usize,
        out: &mut Vec<String>,
    ) {
        if !file_glob.is_empty() {
            let fname = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !glob_pattern_matches(file_glob, &fname) {
                return;
            }
        }
        let Ok(meta) = fs::metadata(path) else {
            return;
        };
        if meta.len() > 512 * 1024 {
            return;
        }
        let Ok(content) = fs::read_to_string(path) else {
            return;
        };
        let all_lines: Vec<&str> = content.lines().collect();
        let mut file_hits = 0usize;
        let disp = path.to_string_lossy();
        for (idx, &line) in all_lines.iter().enumerate() {
            if line.len() > 500 {
                continue;
            }
            let line_low = line.to_lowercase();
            if terms.iter().any(|t| line_low.contains(&t.to_lowercase())) {
                if ctx_n > 0 {
                    let start = idx.saturating_sub(ctx_n);
                    let end = (idx + ctx_n).min(all_lines.len().saturating_sub(1));
                    for (c_idx, &c_line) in all_lines[start..=end].iter().enumerate() {
                        let abs_idx = start + c_idx;
                        let sep = if abs_idx == idx { ':' } else { '-' };
                        let clipped: String = c_line.chars().take(220).collect();
                        out.push(format!("{}{}{}{}{}", disp, sep, abs_idx + 1, sep, clipped));
                    }
                } else {
                    let clipped: String = line.chars().take(220).collect();
                    out.push(format!("{}:{}:{}", disp, idx + 1, clipped));
                }
                file_hits += 1;
                if file_hits >= 10 || out.len() >= 80 {
                    break;
                }
            }
        }
    }
    fn walk_search(
        cur: &Path,
        depth: usize,
        terms: &[String],
        file_glob: &str,
        ctx_n: usize,
        out: &mut Vec<String>,
    ) {
        if depth > 6 || out.len() >= 80 {
            return;
        }
        let Ok(rd) = fs::read_dir(cur) else {
            return;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if out.len() >= 80 {
                return;
            }
            let fname = entry.file_name();
            let name = fname.to_string_lossy();
            let p = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                if is_ignored_dir_name(&name, false) {
                    continue;
                }
                walk_search(&p, depth + 1, terms, file_glob, ctx_n, out);
            } else if !name.starts_with('.') {
                search_file(&p, terms, file_glob, ctx_n, out);
            }
        }
    }
    if root.is_file() {
        search_file(root, &terms, file_glob, context_lines, &mut results);
    } else {
        walk_search(root, 0, &terms, file_glob, context_lines, &mut results);
    }
    if results.is_empty() {
        bm25_ast_block_search(root, pattern, file_glob)
            .unwrap_or_else(|| "(no matches)".to_string())
    } else {
        results.join("\n")
    }
}

pub(crate) fn normalize_tr_ascii(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            'İ' | 'I' | 'ı' | 'i' => out.push('i'),
            'Ş' | 'ş' => out.push('s'),
            'Ğ' | 'ğ' => out.push('g'),
            'Ü' | 'ü' => out.push('u'),
            'Ö' | 'ö' => out.push('o'),
            'Ç' | 'ç' => out.push('c'),
            c => out.push(c.to_ascii_lowercase()),
        }
    }
    out
}

pub(crate) fn tokenize_identifier_and_query(raw: &str) -> Vec<String> {
    let mut expanded = String::with_capacity(raw.len() + 16);
    let mut prev_lower = false;
    for ch in raw.chars() {
        if ch.is_uppercase() && prev_lower {
            expanded.push(' ');
        }
        prev_lower = ch.is_lowercase();
        expanded.push(ch);
    }
    let norm = normalize_tr_ascii(&expanded);
    let mut tokens: Vec<String> = Vec::new();
    for part in norm.split(|c: char| !c.is_ascii_alphanumeric()) {
        if part.len() >= 2
            && !matches!(
                part,
                "fn" | "def"
                    | "let"
                    | "const"
                    | "var"
                    | "pub"
                    | "the"
                    | "and"
                    | "for"
                    | "ile"
                    | "icin"
                    | "bir"
            )
            && !tokens.iter().any(|t| t == part)
        {
            tokens.push(part.to_string());
        }
    }
    tokens
}

fn is_ast_block_boundary(trimmed: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "pub fn ",
        "pub(crate) fn ",
        "pub async fn ",
        "pub(crate) async fn ",
        "async fn ",
        "fn ",
        "pub struct ",
        "pub(crate) struct ",
        "struct ",
        "pub enum ",
        "enum ",
        "pub trait ",
        "trait ",
        "impl ",
        "impl<",
        "def ",
        "async def ",
        "class ",
        "export function ",
        "export async function ",
        "export default function ",
        "function ",
        "export class ",
        "export interface ",
        "interface ",
        "export type ",
        "export const ",
        "func ",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

#[derive(Debug)]
struct AstCodeBlock {
    path: String,
    start_line: usize,
    end_line: usize,
    signature: String,
    norm_sig: String,
    norm_body: String,
    preview_line: Option<(usize, String)>,
}

/// Zero-latency (<5ms) Rust BM25 + AST block semantic fallback when regex/literal `search` finds 0 matches.
pub(crate) fn bm25_ast_block_search(root: &Path, pattern: &str, file_glob: &str) -> Option<String> {
    let query_tokens = tokenize_identifier_and_query(pattern);
    if query_tokens.is_empty() {
        return None;
    }
    let mut files: Vec<PathBuf> = Vec::new();
    fn collect_source_files(dir: &Path, depth: usize, file_glob: &str, out: &mut Vec<PathBuf>) {
        if depth > 6 || out.len() >= 250 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if out.len() >= 250 {
                break;
            }
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if name.starts_with('.') || is_ignored_dir_name(&name, false) {
                    continue;
                }
                collect_source_files(&p, depth + 1, file_glob, out);
            } else if !name.starts_with('.')
                && (file_glob.is_empty() || glob_pattern_matches(file_glob, &name))
            {
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(
                    ext.as_str(),
                    "rs" | "ts"
                        | "tsx"
                        | "js"
                        | "jsx"
                        | "py"
                        | "go"
                        | "swift"
                        | "kt"
                        | "java"
                        | "c"
                        | "cpp"
                        | "h"
                        | "rb"
                        | "php"
                        | "md"
                        | "toml"
                ) {
                    out.push(p);
                }
            }
        }
    }
    if root.is_file() {
        files.push(root.to_path_buf());
    } else {
        collect_source_files(root, 0, file_glob, &mut files);
    }
    if files.is_empty() {
        return None;
    }

    let mut blocks: Vec<AstCodeBlock> = Vec::new();
    for file_path in &files {
        let Ok(meta) = fs::metadata(file_path) else {
            continue;
        };
        if meta.len() > 512 * 1024 {
            continue;
        }
        let Ok(content) = fs::read_to_string(file_path) else {
            continue;
        };
        let lines: Vec<&str> = content.lines().collect();
        if lines.is_empty() {
            continue;
        }
        let display_path = file_path.display().to_string();
        let mut boundaries: Vec<usize> = Vec::new();
        for (idx, line) in lines.iter().enumerate() {
            if is_ast_block_boundary(line.trim_start()) {
                boundaries.push(idx);
            }
        }
        if boundaries.is_empty() {
            let chunk = 35usize;
            let mut idx = 0;
            while idx < lines.len() {
                boundaries.push(idx);
                idx += chunk;
            }
        }
        for (b_idx, &start_idx) in boundaries.iter().enumerate() {
            let end_idx = boundaries
                .get(b_idx + 1)
                .map(|&next| next.saturating_sub(1))
                .unwrap_or_else(|| lines.len().saturating_sub(1))
                .min(start_idx + 80);
            let slice = &lines[start_idx..=end_idx];
            let sig = lines[start_idx].trim().to_string();
            let norm_sig = normalize_tr_ascii(&format!("{} {}", display_path, sig));
            let body_joined = slice.join("\n");
            let norm_body = normalize_tr_ascii(&body_joined);
            if !query_tokens
                .iter()
                .any(|t| norm_body.contains(t.as_str()) || norm_sig.contains(t.as_str()))
            {
                continue;
            }
            let mut preview_line = None;
            for (offset, raw_l) in slice.iter().enumerate().skip(1) {
                let norm_l = normalize_tr_ascii(raw_l);
                if query_tokens.iter().any(|t| norm_l.contains(t.as_str())) {
                    preview_line = Some((start_idx + 1 + offset, raw_l.trim().to_string()));
                    break;
                }
            }
            blocks.push(AstCodeBlock {
                path: display_path.clone(),
                start_line: start_idx + 1,
                end_line: end_idx + 1,
                signature: sig,
                norm_sig,
                norm_body,
                preview_line,
            });
        }
    }
    if blocks.is_empty() {
        return None;
    }

    let n_docs = (blocks.len() as f64).max(1.0);
    let avg_dl = (blocks.iter().map(|b| b.norm_body.len()).sum::<usize>() as f64 / n_docs).max(1.0);
    let mut df: Vec<usize> = vec![0; query_tokens.len()];
    for b in &blocks {
        for (i, t) in query_tokens.iter().enumerate() {
            if b.norm_body.contains(t.as_str()) || b.norm_sig.contains(t.as_str()) {
                df[i] += 1;
            }
        }
    }

    let k1 = 1.5_f64;
    let b_param = 0.75_f64;
    let mut scored: Vec<(f64, usize, &AstCodeBlock)> = Vec::new();
    for b in &blocks {
        let dl = b.norm_body.len() as f64;
        let mut score = 0.0_f64;
        let mut matched_terms = 0usize;
        for (i, t) in query_tokens.iter().enumerate() {
            let tf_body = b.norm_body.matches(t.as_str()).count() as f64;
            let tf_sig = b.norm_sig.matches(t.as_str()).count() as f64;
            let tf = tf_body + tf_sig * 2.5;
            if tf > 0.0 {
                matched_terms += 1;
                let doc_freq = df[i] as f64;
                let idf = ((n_docs - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln();
                let denom = tf + k1 * (1.0 - b_param + b_param * (dl / avg_dl));
                score += idf * ((tf * (k1 + 1.0)) / denom.max(0.001));
            }
        }
        // Require either >=2 distinct query tokens or a single token >=4 chars that hits a symbol/body
        if matched_terms >= 2
            || (matched_terms == 1 && query_tokens[0].len() >= 3 && query_tokens.len() == 1)
        {
            scored.push((score, matched_terms, b));
        }
    }
    if scored.is_empty() {
        return None;
    }
    scored.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal))
    });

    let mut out_lines = Vec::new();
    out_lines.push(format!(
        "[SPAVN BM25+AST Semantic Fallback — regex matched 0 lines; top {} symbol block(s) for `{}`]:",
        scored.len().min(8),
        pattern
    ));
    for (score, _, blk) in scored.into_iter().take(8) {
        out_lines.push(format!(
            "{}:{}-{}: [score={:.2}] {}",
            blk.path, blk.start_line, blk.end_line, score, blk.signature
        ));
        if let Some((ln, ref text)) = blk.preview_line {
            out_lines.push(format!("  L{}: {}", ln, text));
        }
    }
    Some(out_lines.join("\n"))
}

/// Locates `rg`, preferring PATH so any install manager works.
///
/// Homebrew puts `rg` in a prefix that is not always on the PATH of a GUI-launched process, which
/// is why the absolute locations are tried at all; they are a fallback, never the first guess.
pub(crate) fn rg_binary() -> &'static str {
    for candidate in ["/opt/homebrew/bin/rg", "/usr/local/bin/rg", "/usr/bin/rg"] {
        if Path::new(candidate).exists() {
            return candidate;
        }
    }
    "rg"
}

/// True when the local `rg` understands `--max-columns-preview`.
///
/// The flag only exists in ripgrep ≥ 12. An unknown flag makes `rg` exit 2 with an empty stdout,
/// so on an older distro package every `search` would have looked like `(no matches)`. Probing the
/// help text answers "does this build know the flag" directly; a version comparison would need a
/// hand-maintained cutoff table and still miss distro backports. Cached: one process, one probe.
pub(crate) fn rg_supports_max_columns_preview() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        Command::new(rg_binary())
            .arg("--help")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).contains("--max-columns-preview"))
            .unwrap_or(false)
    })
}

/// Result-line and per-line column ceilings for `search`, applied to remote and local output
/// alike. A remote `rg` used to return the raw stream: `--max-count` is per *file*, so a single
/// call over a documentation tree could return megabytes (one markdown table row measured
/// 2.7 MB) and shove an entire session past its context window.
pub(crate) const SEARCH_MAX_LINES: usize = 80;
pub(crate) const SEARCH_MAX_COLUMNS: usize = 220;

/// Caps `search` output to [`SEARCH_MAX_LINES`] lines of at most [`SEARCH_MAX_COLUMNS`] chars.
pub(crate) fn clamp_search_lines(raw: &str) -> String {
    let mut out = String::new();
    for line in raw.lines().take(SEARCH_MAX_LINES) {
        if !out.is_empty() {
            out.push('\n');
        }
        if line.chars().count() > SEARCH_MAX_COLUMNS {
            out.extend(line.chars().take(SEARCH_MAX_COLUMNS));
            out.push('…');
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Deadline for one remote `search`/`glob`/`read` round trip. `ConnectTimeout` only covers the TCP
/// handshake, so a remote `rg` crawling a huge tree would hang the turn forever.
pub(crate) const REMOTE_CMD_TIMEOUT_SEC: u64 = 20;

/// One `ssh <host> <cmd>` run with a bounded wait and a bounded capture.
///
/// `Command::output()` buffered the whole stream for as long as the remote side kept streaming, so
/// a single remote search could both hang the turn and pull megabytes into memory before any clamp
/// ran. `run_command_with_timeout` caps the capture at [`crate::tools::MAX_CAPTURE_BYTES`] and kills
/// the whole process group on expiry.
fn ssh_run(ssh_host: &str, remote_cmd: &str) -> Result<(i32, String, String, bool), String> {
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "ConnectTimeout=6", ssh_host, remote_cmd]);
    run_command_with_timeout(cmd, REMOTE_CMD_TIMEOUT_SEC).map(|(code, out, err, timed_out)| {
        (
            code,
            String::from_utf8_lossy(&out).to_string(),
            String::from_utf8_lossy(&err).to_string(),
            timed_out,
        )
    })
}

/// Interprets one remote `search` result.
///
/// `rg` exits 1 when nothing matches, so empty stdout alone cannot distinguish a miss from a failed
/// ssh/rg invocation — the old branch reported both as `(no matches)` and hid real errors.
fn remote_search_result(
    ssh_host: &str,
    code: i32,
    stdout: &str,
    stderr: &str,
    timed_out: bool,
) -> String {
    let mut out = clamp_search_lines(stdout);
    if out.trim().is_empty() {
        if timed_out {
            return format!(
                "(no matches before the {}s remote timeout)",
                REMOTE_CMD_TIMEOUT_SEC
            );
        }
        if code <= 1 {
            return "(no matches)".to_string();
        }
        return format!(
            "Remote search failed (ssh {}, exit {}): {}",
            ssh_host,
            code,
            stderr.trim()
        );
    }
    if timed_out {
        out.push_str(&format!(
            "\n[SPAVN Search: remote {}s limit reached, showing initial matches]",
            REMOTE_CMD_TIMEOUT_SEC
        ));
    }
    out
}

/// Builds the ssh payload behind a remote `search`.
///
/// Split out of [`remote_search_output`] so the shell text can be syntax-checked and asserted in
/// tests without an ssh round trip. The `--max-columns-preview` capability is probed *on the
/// remote side*: the local `rg` version says nothing about the binary installed on the host, and an
/// unknown flag would make `rg` exit 2 with no matches at all.
fn remote_search_command(
    pattern: &str,
    remote_path: &str,
    rg_flags: &str,
    context_lines: usize,
    file_glob: &str,
    case_sensitive: bool,
) -> String {
    let q_pat = shell_quote_remote_path(pattern);
    let q_path = shell_quote_remote_path(remote_path);
    let grep_flags = grep_fallback_flags(context_lines, file_glob, remote_path);
    let rg_cmd = format!(
        "rgp=; rg --help 2>/dev/null | grep -q -- --max-columns-preview && rgp=--max-columns-preview; \
         rg -n --max-count 10 --max-depth 6 --max-filesize 512K \
            --max-columns {} $rgp{}{} -- {} {}",
        SEARCH_MAX_COLUMNS,
        rg_flags,
        remote_ignore_glob_args(),
        q_pat,
        q_path
    );
    let grep_cmd = format!(
        "grep -rnE{}{} --exclude-dir=node_modules --exclude-dir=.git \
            --exclude-dir=target --exclude-dir=dist -- {} {}",
        if case_sensitive { "" } else { "i" },
        grep_flags,
        q_pat,
        q_path
    );
    format!(
        "export PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\"; \
         if command -v rg >/dev/null 2>&1; then {}; else {}; fi",
        capped_remote_pipe(&rg_cmd, SEARCH_MAX_LINES),
        capped_remote_pipe(&grep_cmd, SEARCH_MAX_LINES)
    )
}

/// `-g` arguments for the remote branches, mirroring [`RG_IGNORE_GLOBS`].
///
/// The local branches already exclude build/VCS trees, but a remote `rg ... -g '**/*'` *overrides*
/// the gitignore and hidden filters, so a `glob` over a project root came back as
/// `.git/objects/...` and the model paid for every one of those lines in context.
fn remote_ignore_glob_args() -> String {
    RG_IGNORE_GLOBS
        .iter()
        .map(|pat| format!(" -g {}", shell_quote_remote_path(pat)))
        .collect()
}

/// Runs one remote command and caps its output at `limit` lines **without losing its exit status**.
///
/// `cmd | head -n N` reports `head`'s status, so a failed `rg` (exit 2: missing path, unreadable
/// tree, bad regex) reached the caller as exit 0 with empty stdout — the exact "miss vs failure"
/// distinction [`remote_search_result`] exists to preserve. The left side of the pipe parks its own
/// status in a temp file, and that value becomes the shell's exit code.
fn capped_remote_pipe(cmd: &str, limit: usize) -> String {
    format!(
        "st=$(mktemp 2>/dev/null || echo \"/tmp/spavn-rc.$$\"); \
         {{ ( {cmd} ) ; echo $? > \"$st\"; }} | head -n {limit}; \
         rc=$(cat \"$st\" 2>/dev/null || echo 0); rm -f \"$st\"; exit $rc"
    )
}

/// Runs `search` on a remote host with the same guards the local `rg` branch uses:
/// depth/file-size/column caps inside `rg`, a server-side line ceiling, and a final
/// [`clamp_search_lines`] pass so neither branch can flood the model context.
#[allow(clippy::too_many_arguments)]
fn remote_search_output(
    ssh_host: &str,
    pattern: &str,
    remote_path: &str,
    rg_flags: &str,
    context_lines: usize,
    file_glob: &str,
    case_sensitive: bool,
) -> String {
    let remote_cmd = remote_search_command(
        pattern,
        remote_path,
        rg_flags,
        context_lines,
        file_glob,
        case_sensitive,
    );
    match ssh_run(ssh_host, &remote_cmd) {
        Ok((code, stdout, stderr, timed_out)) => {
            remote_search_result(ssh_host, code, &stdout, &stderr, timed_out)
        }
        Err(e) => format!("Remote search error: {}", e),
    }
}

/// `glob` over ssh. Both call sites (an explicit `host:` prefix and the default remote host) used
/// to duplicate this command string *and* the unbounded `output()` wait.
fn remote_glob_output(
    ssh_host: &str,
    pattern: &str,
    remote_path: &str,
    limit: usize,
    hidden: bool,
) -> String {
    let q_path = shell_quote_remote_path(remote_path);
    // Mirrors the local branch (see [`exec_glob`]): brace-expanded positives first, then the
    // negations that must win over them, because ripgrep globs are last-match-wins and a positive
    // glob also bypasses the implicit hidden filter.
    let mut glob_args = String::new();
    for expanded in expand_glob_braces(pattern) {
        glob_args.push_str(&format!(" -g {}", shell_quote_remote_path(&expanded)));
    }
    if !hidden {
        glob_args.push_str(&format!(" -g {}", shell_quote_remote_path("!**/.*")));
    }
    glob_args.push_str(&remote_ignore_glob_args());
    let rg_cmd = format!(
        "rg --files --color never {} {} -- {}",
        if hidden { "--hidden" } else { "" },
        glob_args,
        q_path
    );
    let find_cmd = format!(
        "find {} {} {} -print",
        q_path,
        find_prune_expr(hidden),
        find_filter_expr(pattern)
    );
    let remote_cmd = format!(
        "export PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\"; \
         if command -v rg >/dev/null 2>&1; then {}; else {}; fi",
        capped_remote_pipe(&rg_cmd, limit),
        capped_remote_pipe(&find_cmd, limit)
    );
    match ssh_run(ssh_host, &remote_cmd) {
        Ok((code, stdout, stderr, timed_out)) => {
            let listing: String = stdout
                .lines()
                .filter(|l| !l.trim().is_empty())
                .take(limit)
                .collect::<Vec<_>>()
                .join("\n");
            if listing.is_empty() {
                if timed_out {
                    return format!(
                        "(no files match `{}` in {}:{} before the {}s remote timeout)",
                        pattern, ssh_host, remote_path, REMOTE_CMD_TIMEOUT_SEC
                    );
                }
                if code <= 1 {
                    return format!(
                        "(no files match `{}` in {}:{})",
                        pattern, ssh_host, remote_path
                    );
                }
                return format!(
                    "Remote glob failed (ssh {}, exit {}): {}",
                    ssh_host,
                    code,
                    stderr.trim()
                );
            }
            listing
        }
        Err(e) => format!("Remote glob error: {}", e),
    }
}

pub(crate) fn exec_search(ctx: &mut ToolContext, args: &Value) -> String {
    let pattern = get_str_alias(args, &["pattern", "query", "regex", "search"]);
    let raw_path = {
        let p = get_str_alias(args, &["path", "dir", "directory", "file"]);
        if p.is_empty() {
            "."
        } else {
            p
        }
    };
    let explicit_host = get_str_alias(args, &["host", "target"]);

    let file_glob = get_str_alias(args, &["glob", "file_pattern", "include"]);
    let case_sensitive = args
        .get("case_sensitive")
        .or_else(|| args.get("case"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let context_lines = args
        .get("context")
        .or_else(|| args.get("context_lines"))
        .and_then(|v| v.as_u64())
        .map(|v| (v as usize).min(8))
        .unwrap_or(0);
    let mut rg_flags = String::new();
    if !case_sensitive {
        rg_flags.push_str(" -i");
    }
    if context_lines > 0 {
        rg_flags.push_str(&format!(" -C {}", context_lines));
    }
    if !file_glob.is_empty() {
        rg_flags.push_str(&format!(" -g {}", shell_quote_remote_path(file_glob)));
    }

    if let Some((ssh_host, remote_path)) = split_remote_prefix(raw_path) {
        return remote_search_output(
            &ssh_host,
            pattern,
            remote_path,
            &rg_flags,
            context_lines,
            file_glob,
            case_sensitive,
        );
    }

    let target_host = if !explicit_host.is_empty() {
        explicit_host
    } else {
        ctx.default_host.as_str()
    };
    if target_host != "local" && !target_host.is_empty() {
        if let Err(blocked) = validate_host_arg(target_host) {
            return blocked;
        }
        let ssh_host = resolve_ssh_target(target_host);
        return remote_search_output(
            &ssh_host,
            pattern,
            raw_path,
            &rg_flags,
            context_lines,
            file_glob,
            case_sensitive,
        );
    }

    let raw_paths: Vec<&str> = raw_path
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let mut resolved_paths: Vec<PathBuf> = Vec::new();
    for rp in &raw_paths {
        if let Err(blocked) = ctx.enforce_path(rp, false, "search") {
            return blocked;
        }
        resolved_paths.push(ctx.resolve_local_path(rp));
    }
    let path = resolved_paths
        .first()
        .cloned()
        .unwrap_or_else(|| ctx.resolve_local_path("."));
    let mut cmd = Command::new(rg_binary());
    cmd.args([
        "-n",
        "--max-count",
        "10",
        "--max-depth",
        "6",
        "--max-filesize",
        "512K",
        "--max-columns",
        &SEARCH_MAX_COLUMNS.to_string(),
    ]);
    if rg_supports_max_columns_preview() {
        cmd.arg("--max-columns-preview");
    }
    if !case_sensitive {
        cmd.arg("-i");
    }
    if context_lines > 0 {
        cmd.args(["-C", &context_lines.to_string()]);
    }
    if !file_glob.is_empty() {
        cmd.args(["-g", file_glob]);
    }
    push_ignore_globs(&mut cmd);
    cmd.args(["-e", pattern, "--"]);
    for p in &resolved_paths {
        cmd.arg(p.as_os_str());
    }
    match run_command_with_timeout(cmd, 8) {
        Ok((_, stdout, _, timed_out)) => {
            let raw = String::from_utf8_lossy(&stdout);
            let mut lines: Vec<String> = clamp_search_lines(&raw)
                .lines()
                .take(SEARCH_MAX_LINES)
                .map(|s| s.to_owned())
                .collect();
            if timed_out {
                lines.push(
                    crate::config::tr_en(
                        "[SPAVN Search: 8s zaman sınırı doldu, ilk eşleşmeler gösteriliyor]",
                        "[SPAVN Search: 8s time limit reached, showing initial matches]",
                    )
                    .to_owned(),
                );
            }
            if lines.is_empty() {
                bm25_ast_block_search(&path, pattern, file_glob)
                    .unwrap_or_else(|| "(no matches)".to_string())
            } else {
                lines.join("\n")
            }
        }
        Err(e) if e.contains("not installed") => {
            native_search_fallback(&path, pattern, file_glob, context_lines)
        }
        Err(e) => format!("Search error: {}", e),
    }
}

/// Default and hard cap for `glob` results: enough for a real project, small enough that a
/// runaway pattern cannot flood the model context.
pub(crate) const GLOB_DEFAULT_LIMIT: usize = 100;
pub(crate) const GLOB_MAX_LIMIT: usize = 1000;
pub(crate) fn exec_glob(ctx: &mut ToolContext, args: &Value) -> String {
    let pattern = {
        let p = get_str_alias(args, &["pattern", "glob", "query", "name", "match"]);
        if p.is_empty() {
            return "glob: missing `pattern` (e.g. `**/*.rs`)".to_string();
        }
        p
    };
    let raw_path = {
        let p = get_str_alias(args, &["path", "dir", "directory", "root", "cwd"]);
        if p.is_empty() {
            "."
        } else {
            p
        }
    };
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| (v as usize).clamp(1, GLOB_MAX_LIMIT))
        .unwrap_or(GLOB_DEFAULT_LIMIT);
    let hidden = args
        .get("hidden")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let explicit_host = get_str_alias(args, &["host", "target"]);

    if let Some((ssh_host, remote_path)) = split_remote_prefix(raw_path) {
        return remote_glob_output(&ssh_host, pattern, remote_path, limit, hidden);
    }

    let target_host = if !explicit_host.is_empty() {
        explicit_host
    } else {
        ctx.default_host.as_str()
    };
    if target_host != "local" && !target_host.is_empty() {
        if let Err(blocked) = validate_host_arg(target_host) {
            return blocked;
        }
        let ssh_host = resolve_ssh_target(target_host);
        return remote_glob_output(&ssh_host, pattern, raw_path, limit, hidden);
    }

    if let Err(blocked) = ctx.enforce_path(raw_path, false, "glob") {
        return blocked;
    }
    let path = ctx.resolve_local_path(raw_path);

    // Order matters: ripgrep applies `-g` overrides last-match-wins, and a *positive* glob also
    // bypasses the implicit hidden filter. So the pattern goes first, and the negations that
    // should win over it (dotfiles, build dirs) go last.
    let mut cmd = Command::new(rg_binary());
    cmd.args(["--files", "--color", "never"]);
    if hidden {
        cmd.arg("--hidden");
    }
    for expanded_pat in expand_glob_braces(pattern) {
        cmd.args(["-g", &expanded_pat]);
    }
    if !hidden {
        cmd.args(["-g", "!**/.*"]);
    }
    push_ignore_globs(&mut cmd);
    if path.is_dir() {
        cmd.current_dir(&path);
    } else {
        cmd.arg(path.as_os_str());
    }

    match run_command_with_timeout(cmd, 8) {
        Ok((_, stdout, _, timed_out)) => {
            let raw = String::from_utf8_lossy(&stdout);
            let lines: Vec<&str> = raw
                .lines()
                .filter(|l| !l.trim().is_empty())
                .take(limit)
                .collect();
            if lines.is_empty() {
                return format!("(no files match `{}` in {})", pattern, path.display());
            }
            let truncated = !timed_out && lines.len() == limit;
            let mut out = lines.join("\n");
            if timed_out {
                out.push_str("\n[glob: 8s time limit reached, showing the first matches]");
            } else if truncated {
                out.push_str(&format!(
                    "\n[glob: limit {} reached — narrow the pattern or pass a higher `limit`]",
                    limit
                ));
            }
            out
        }
        Err(e) if e.contains("not installed") => {
            native_glob_fallback(&path, pattern, limit, hidden)
        }
        Err(e) => format!("Glob error: {}", e),
    }
}

/// The recall/remember scripts reach a remote brain over SSH (recall alone allows 25 s for it
/// plus a local fallback); an unreachable or hung host must not stall the turn past this.
const MEMORY_BACKEND_TIMEOUT_SECS: u64 = 45;

const MEMORY_KINDS: [&str; 5] = ["durum", "karar", "bilgi", "tercih", "not"];

fn memory_args_error(problem: &str) -> String {
    format!(
        "memory error: {}. Expected: {}.",
        problem,
        expected_args_shape("memory").unwrap_or_default()
    )
}

/// Runs a memory backend script; `None` when it failed, printed nothing, or hit the deadline.
fn run_memory_script(script: &Path, script_args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("python3");
    cmd.arg(script).args(script_args);
    match run_command_with_timeout(cmd, MEMORY_BACKEND_TIMEOUT_SECS) {
        Ok((0, stdout, _, false)) => {
            let text = String::from_utf8_lossy(&stdout).into_owned();
            (!text.trim().is_empty()).then_some(text)
        }
        _ => None,
    }
}

pub(crate) fn exec_memory(ctx: &mut ToolContext, args: &Value) -> String {
    let op = args.get("op").and_then(|v| v.as_str()).unwrap_or("recall");
    if op != "recall" && op != "remember" {
        return memory_args_error(&format!(
            "unknown op '{}'",
            op.chars().take(40).collect::<String>()
        ));
    }
    let query = get_str_alias(args, &["query", "text", "content", "note"]);
    if query.trim().is_empty() {
        return memory_args_error("missing required non-empty 'query'");
    }
    let cfg = load_user_config();
    let cwd = crate::memory::current_workdir();

    if op == "remember" {
        if ctx.access == AccessMode::Safe && !prompt_user_approval(ctx, "Remember", query) {
            return "User rejected memory write in SAFE mode.".to_string();
        }
        let raw_kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("not");
        let kind = if MEMORY_KINDS.contains(&raw_kind) {
            raw_kind
        } else {
            "not"
        };
        // Sharpshooter-style project decision bank: explicit category writes
        // architecture.md / product.md / style.md and is injected into future sessions.
        if let Some(category) = args
            .get("category")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return match crate::memory::record_project_decision(&cwd, category, query) {
                Ok(path) => format!(
                    "{}🧠 Project decision saved ({}, {}): {}{}",
                    CYAN,
                    category,
                    kind,
                    path.display(),
                    RESET
                ),
                Err(e) => format!("memory error: {}", e),
            };
        }
        // `karar` / `tercih` with no category still feed the project decision bank
        // (architecture / style respectively) in addition to the existing sink.
        let implicit_category = match kind {
            "karar" => Some("architecture"),
            "tercih" => Some("style"),
            _ => None,
        };
        if let Some(category) = implicit_category {
            let _ = crate::memory::record_project_decision(&cwd, category, query);
        }
        if let Some(ref remember_bin) = cfg.memory_remember_bin {
            let script_path = expand_tilde(remember_bin);
            if script_path.exists() {
                if let Some(out) = run_memory_script(&script_path, &[kind, query, "spavn"]) {
                    return format!(
                        "{}🧠 Saved to memory ({}): {}{}",
                        CYAN,
                        kind,
                        out.trim(),
                        RESET
                    );
                }
            }
        }
        let pin =
            crate::spavn_engine::add_pin(&cwd, &format!("[{}] {}", kind.to_uppercase(), query));
        return format!(
            "{}📌 Saved to Spavn Project Memory (Pin #{}): {}{}",
            CYAN, pin.id, pin.content, RESET
        );
    }

    if let Some(ref recall_bin) = cfg.memory_recall_bin {
        let script_path = expand_tilde(recall_bin);
        if script_path.exists() {
            if let Some(text) = run_memory_script(&script_path, &[query]) {
                return text;
            }
        }
    }

    let arts = crate::spavn_engine::retrieve_relevant_artifacts(&cwd, query, 5);
    if arts.is_empty() {
        "(No matching memory record found)".to_string()
    } else {
        arts.into_iter()
            .map(|a| format!("- [{}] ({}): {}", a.ts, a.files.join(", "), a.summary))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Parses tool-call arguments, tolerating code fences and prose around one JSON object.
/// `Err` names the defect: unrecoverable JSON, or a repeated top-level key. A local model in a
/// repetition loop emitted `"kind":"durum"` 2518 times; serde keeps the last value silently, and
/// the old `{}` fallback for the truncated form ran the tool with no arguments at all.
pub(crate) fn parse_args_resilient(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }
    let stripped = trimmed
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    let object_span = match (stripped.find('{'), stripped.rfind('}')) {
        (Some(s), Some(e)) if s < e => Some(&stripped[s..=e]),
        _ => None,
    };
    let parsed = [Some(trimmed), Some(stripped), object_span]
        .into_iter()
        .flatten()
        .find_map(|text| {
            serde_json::from_str::<Value>(text)
                .ok()
                .map(|value| (text, value))
        });
    match parsed {
        Some((text, value)) => match value.is_object().then(|| most_repeated_key(text)).flatten() {
            Some((key, count)) => Err(format!("key '{}' appears {} times", key, count)),
            None => Ok(value),
        },
        None if trimmed.ends_with('}') => Err(format!("not valid JSON ({} bytes)", trimmed.len())),
        None => Err(format!(
            "not valid JSON ({} bytes, cut off before the closing `}}`)",
            trimmed.len()
        )),
    }
}

/// The top-level key that occurs most often, if any occurs more than once.
fn most_repeated_key(object_json: &str) -> Option<(String, usize)> {
    struct KeyCounter;
    impl<'de> serde::de::Visitor<'de> for KeyCounter {
        type Value = Option<(String, usize)>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON object")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut counts: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            while let Some(key) = map.next_key::<String>()? {
                map.next_value::<serde::de::IgnoredAny>()?;
                *counts.entry(key).or_default() += 1;
            }
            Ok(counts
                .into_iter()
                .filter(|(_, n)| *n > 1)
                .max_by_key(|(_, n)| *n))
        }
    }
    let mut de = serde_json::Deserializer::from_str(object_json);
    serde::Deserializer::deserialize_map(&mut de, KeyCounter)
        .ok()
        .flatten()
}

/// Compact argument shape from the tool schema, e.g. `{"op":"recall"|"remember","query":string}`;
/// optional keys carry `?`. `None` for names the schema does not define (aliases, MCP tools).
pub(crate) fn expected_args_shape(tool: &str) -> Option<String> {
    let defs = tool_definitions_for_phase(crate::spavn_engine::AgentPhase::Code);
    let params = defs.as_array()?.iter().find_map(|d| {
        let f = d.get("function")?;
        (f.get("name")?.as_str()? == tool).then(|| f.get("parameters"))?
    })?;
    let required: Vec<&str> = params
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let fields: Vec<String> = params
        .get("properties")?
        .as_object()?
        .iter()
        .map(|(key, prop)| {
            let ty = match prop.get("enum").and_then(Value::as_array) {
                Some(values) => values
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("|"),
                None => prop
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("any")
                    .to_string(),
            };
            let opt = if required.contains(&key.as_str()) {
                ""
            } else {
                "?"
            };
            format!("\"{}\"{}:{}", key, opt, ty)
        })
        .collect();
    Some(format!("{{{}}}", fields.join(",")))
}

/// One-line rejection for arguments `parse_args_resilient` refused. Nothing runs, so a repeated
/// identical bad call costs no backend time; the model gets the defect and the shape to resend.
pub(crate) fn malformed_args_error(tool: &str, defect: &str) -> String {
    let schema_name = match tool {
        "recall_memory" | "remember" => "memory",
        other => other,
    };
    let shape = expected_args_shape(schema_name)
        .map(|s| format!(" Expected: {}.", s))
        .unwrap_or_default();
    format!(
        "Tool '{}' rejected, nothing ran: arguments {}.{} Resend one complete JSON object with each key exactly once.",
        tool, defect, shape
    )
}

pub(crate) fn exec_skill(args: &Value) -> String {
    let name = get_str_alias(args, &["name", "skill", "id", "query"]);
    if name.is_empty() {
        let all = crate::skills::discover_skills();
        let names: Vec<String> = all
            .into_iter()
            .map(|s| format!("@{} ({})", s.name, s.summary))
            .collect();
        return format!("Available skills:\n{}", names.join("\n"));
    }
    if let Some((entry, content)) = crate::skills::load_skill_content(name) {
        format!(
            "# Loaded Skill: @{} ({})\n{}",
            entry.name,
            entry.path.display(),
            content.trim()
        )
    } else {
        format!(
            "Skill '{}' not found. Use `/skills` to list available skills.",
            name
        )
    }
}

/// Structural AST search and rewrite through the optional `ast-grep` CLI.
///
/// A rewrite is held to the same contract as `edit`: PLAN lock, write path policy, approval in
/// SAFE, and one undo snapshot per touched file so `/undo` and the verification gate see it.
/// `apply=false` (or no `rewrite`) only reports matches and never touches the tree.
pub(crate) fn exec_ast_grep(ctx: &mut ToolContext, args: &Value) -> String {
    let pattern = get_str_alias(args, &["pattern", "query", "rule"]).trim();
    if pattern.is_empty() {
        return "ast_grep error: missing required 'pattern' parameter.".to_string();
    }
    let raw_path = get_str_alias(args, &["path", "dir", "root"]).trim();
    let target_rel = if raw_path.is_empty() { "." } else { raw_path };
    let rewrite = get_str_alias(args, &["rewrite", "replacement"]);
    let has_rewrite = !rewrite.is_empty();
    let apply = has_rewrite && args.get("apply").and_then(Value::as_bool).unwrap_or(true);
    let lang = get_str_alias(args, &["lang", "language"]).trim();

    if apply && ctx.phase == crate::spavn_engine::AgentPhase::Plan {
        return "[SPAVN] READ-ONLY PHASE (PLAN): `ast_grep` rewrite is locked. Omit `rewrite` or set `apply=false` for a preview.".to_string();
    }
    if let Err(e) = ctx.enforce_path(target_rel, apply, "ast_grep") {
        return e;
    }
    let target_path = ctx.resolve_local_path(target_rel);
    let Some(bin) = ast_grep_available() else {
        return exec_ast_grep_structural_fallback(
            ctx,
            &target_path,
            pattern,
            if has_rewrite { Some(rewrite) } else { None },
            apply,
            lang,
        );
    };

    let mut cmd = Command::new(bin);
    cmd.args([
        "run",
        "--pattern",
        pattern,
        "--json=compact",
        "--color",
        "never",
    ]);
    if !lang.is_empty() {
        cmd.args(["--lang", lang]);
    }
    if has_rewrite {
        cmd.args(["--rewrite", rewrite]);
    }
    cmd.arg(&target_path);
    let matches = match run_command_with_timeout(cmd, 60) {
        Ok((_, _, _, true)) => return "ast_grep error: timed out after 60s.".to_string(),
        // Exit 1 with empty output is ast-grep's "no matches".
        Ok((_, out, err, false)) => match serde_json::from_slice::<Vec<Value>>(&out) {
            Ok(m) => m,
            Err(_) if out.iter().all(u8::is_ascii_whitespace) && err.is_empty() => Vec::new(),
            Err(_) => {
                return format!(
                    "ast_grep error: {}",
                    String::from_utf8_lossy(&err)
                        .trim()
                        .chars()
                        .take(2000)
                        .collect::<String>()
                )
            }
        },
        Err(e) => return format!("ast_grep failed to run `{}`: {}", bin, e),
    };
    if matches.is_empty() {
        return "(no AST matches)".to_string();
    }

    let mut files: Vec<String> = matches
        .iter()
        .filter_map(|m| m.get("file").and_then(Value::as_str).map(str::to_string))
        .collect();
    files.sort();
    files.dedup();

    let mut report = String::new();
    for m in matches.iter().take(200) {
        let file = m.get("file").and_then(Value::as_str).unwrap_or("?");
        let line = m
            .pointer("/range/start/line")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let text = m.get("text").and_then(Value::as_str).unwrap_or("");
        let first = text.lines().next().unwrap_or("");
        match m.get("replacement").and_then(Value::as_str) {
            Some(rep) => report.push_str(&format!(
                "{}:{}: {} → {}\n",
                file,
                line,
                first,
                rep.lines().next().unwrap_or("")
            )),
            None => report.push_str(&format!("{}:{}: {}\n", file, line, first)),
        }
    }
    if matches.len() > 200 {
        report.push_str(&format!("... {} more matches\n", matches.len() - 200));
    }
    if !apply {
        return format!(
            "{} match(es) in {} file(s){}:\n{}",
            matches.len(),
            files.len(),
            if has_rewrite {
                " (dry run, nothing written)"
            } else {
                ""
            },
            report
        );
    }

    for f in &files {
        if ctx.is_external_stale_version(f) {
            return format!(
                "ast_grep rewrite refused: {} changed on disk since you last read it. Re-read it, then retry.",
                f
            );
        }
    }
    if ctx.access == AccessMode::Safe
        && !prompt_user_approval(
            ctx,
            &format!("AST rewrite (ast_grep): {} file(s)", files.len()),
            &report,
        )
    {
        return "User rejected ast_grep rewrite in SAFE mode.".to_string();
    }

    let snapshots: Vec<(String, Option<String>)> = files
        .iter()
        .map(|f| (f.clone(), std::fs::read_to_string(f).ok()))
        .collect();
    let mut apply_cmd = Command::new(bin);
    apply_cmd.args([
        "run",
        "--pattern",
        pattern,
        "--rewrite",
        rewrite,
        "--update-all",
    ]);
    if !lang.is_empty() {
        apply_cmd.args(["--lang", lang]);
    }
    apply_cmd.arg(&target_path);
    match run_command_with_timeout(apply_cmd, 60) {
        Ok((0, _, _, false)) => {}
        Ok((_, _, err, timed_out)) => {
            for (f, prev) in &snapshots {
                if let Some(prev) = prev {
                    let _ = std::fs::write(f, prev);
                }
            }
            return format!(
                "ast_grep rewrite failed{}; files restored: {}",
                if timed_out { " (timeout)" } else { "" },
                String::from_utf8_lossy(&err).trim()
            );
        }
        Err(e) => return format!("ast_grep failed to run `{}`: {}", bin, e),
    }
    for (f, prev) in snapshots {
        ctx.undo_stack.push(UndoSnapshot {
            target: f.clone(),
            previous_content: prev,
            description: "ast_grep".to_string(),
        });
        ctx.record_file_mtime(&f);
    }
    format!(
        "Successfully rewrote {} match(es) in {} file(s):\n{}",
        matches.len(),
        files.len(),
        report
    )
}

fn lang_extensions(lang: &str) -> Option<&'static [&'static str]> {
    match lang.trim().to_ascii_lowercase().as_str() {
        "" => None,
        "rs" | "rust" => Some(&["rs"]),
        "ts" | "typescript" => Some(&["ts", "mts", "cts"]),
        "tsx" => Some(&["tsx"]),
        "js" | "javascript" => Some(&["js", "jsx", "mjs", "cjs"]),
        "py" | "python" => Some(&["py"]),
        "go" | "golang" => Some(&["go"]),
        "kt" | "kotlin" => Some(&["kt", "kts"]),
        "java" => Some(&["java"]),
        "c" => Some(&["c", "h"]),
        "cpp" | "c++" | "cxx" => Some(&["cpp", "cc", "cxx", "hpp", "hh", "h"]),
        "swift" => Some(&["swift"]),
        "sh" | "bash" | "zsh" => Some(&["sh", "bash", "zsh"]),
        _ => None,
    }
}

/// Compiles an ast-grep metavariable pattern (`$A`, `$$$ARGS`) into a whitespace-flexible
/// structural regex, returning `(regex, ordered_var_names)`.
fn compile_structural_pattern(pattern: &str) -> Result<(regex::Regex, Vec<String>), String> {
    let bytes = pattern.as_bytes();
    let mut re = String::new();
    let mut vars: Vec<String> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let variadic = i + 2 < bytes.len() && bytes[i + 1] == b'$' && bytes[i + 2] == b'$';
            let start = if variadic { i + 3 } else { i + 1 };
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_uppercase()
                    || bytes[end].is_ascii_digit()
                    || bytes[end] == b'_')
            {
                end += 1;
            }
            if end > start {
                let name = &pattern[start..end];
                if vars.iter().any(|v| v == name) {
                    // Repeated metavariable: match non-greedily (post-verified for equality).
                    re.push_str(if variadic {
                        r"([\s\S]*?)"
                    } else {
                        r"([^\n,;{}]+?)"
                    });
                } else {
                    vars.push(name.to_string());
                    if variadic {
                        re.push_str(&format!(r"(?P<{name}>[\s\S]*?)"));
                    } else {
                        re.push_str(&format!(r"(?P<{name}>[^\n,;{{}}]+?)"));
                    }
                }
                i = end;
                continue;
            }
        }
        if bytes[i].is_ascii_whitespace() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            re.push_str(r"\s+");
            continue;
        }
        let ch = pattern[i..].chars().next().unwrap();
        let mut buf = [0u8; 4];
        re.push_str(&regex::escape(ch.encode_utf8(&mut buf)));
        i += ch.len_utf8();
    }
    let compiled = regex::Regex::new(&re).map_err(|e| format!("invalid pattern: {e}"))?;
    Ok((compiled, vars))
}

fn expand_structural_rewrite(
    template: &str,
    caps: &regex::Captures<'_>,
    vars: &[String],
) -> String {
    let mut out = template.to_string();
    for v in vars {
        if let Some(m) = caps.name(v) {
            out = out.replace(&format!("$$${v}"), m.as_str());
            out = out.replace(&format!("${v}"), m.as_str());
        }
    }
    out
}

fn collect_structural_files(root: &Path, exts: Option<&[&str]>, out: &mut Vec<PathBuf>) {
    if root.is_file() {
        out.push(root.to_path_buf());
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for path in children {
        if out.len() >= 1500 {
            break;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if matches!(
                name,
                ".git" | "target" | "node_modules" | "dist" | "build" | ".next" | ".venv"
            ) || name.starts_with('.')
            {
                continue;
            }
            collect_structural_files(&path, exts, out);
        } else if path.is_file() {
            if let Some(allowed) = exts {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if !allowed.iter().any(|a| a.eq_ignore_ascii_case(ext)) {
                    continue;
                }
            }
            if path
                .metadata()
                .map(|m| m.len() <= 512 * 1024)
                .unwrap_or(false)
            {
                out.push(path);
            }
        }
    }
}

/// Pure-Rust structural metavariable fallback used when `ast-grep`/`sg` is not on PATH.
pub(crate) fn exec_ast_grep_structural_fallback(
    ctx: &mut ToolContext,
    target_path: &Path,
    pattern: &str,
    rewrite: Option<&str>,
    apply: bool,
    lang: &str,
) -> String {
    let (re, vars) = match compile_structural_pattern(pattern) {
        Ok(v) => v,
        Err(e) => return format!("ast_grep (fallback) error: {e}"),
    };
    let mut candidate_files = Vec::new();
    collect_structural_files(target_path, lang_extensions(lang), &mut candidate_files);

    let mut matched_files: Vec<(String, String, String)> = Vec::new();
    let mut total_matches = 0usize;
    let mut report = String::new();

    for path in candidate_files {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut file_matches = 0usize;
        let path_str = path.to_string_lossy().to_string();
        for caps in re.captures_iter(&content) {
            let Some(m) = caps.get(0) else { continue };
            file_matches += 1;
            total_matches += 1;
            if total_matches <= 200 {
                let line = content[..m.start()].bytes().filter(|&b| b == b'\n').count() + 1;
                let first = m.as_str().lines().next().unwrap_or("");
                if let Some(tpl) = rewrite {
                    let rep = expand_structural_rewrite(tpl, &caps, &vars);
                    report.push_str(&format!(
                        "{}:{}: {} → {}\n",
                        path_str,
                        line,
                        first,
                        rep.lines().next().unwrap_or("")
                    ));
                } else {
                    report.push_str(&format!("{}:{}: {}\n", path_str, line, first));
                }
            }
        }
        if file_matches > 0 {
            let new_content = if let Some(tpl) = rewrite {
                re.replace_all(&content, |caps: &regex::Captures<'_>| {
                    expand_structural_rewrite(tpl, caps, &vars)
                })
                .into_owned()
            } else {
                content.clone()
            };
            matched_files.push((path_str, content, new_content));
        }
    }

    if total_matches == 0 {
        return "(no AST matches)".to_string();
    }
    if total_matches > 200 {
        report.push_str(&format!("... {} more matches\n", total_matches - 200));
    }
    if !apply {
        return format!(
            "{} match(es) in {} file(s) (native structural fallback{}):\n{}",
            total_matches,
            matched_files.len(),
            if rewrite.is_some() {
                ", dry run, nothing written"
            } else {
                ""
            },
            report
        );
    }

    for (f, _, _) in &matched_files {
        if ctx.is_external_stale_version(f) {
            return format!(
                "ast_grep rewrite refused: {} changed on disk since you last read it. Re-read it, then retry.",
                f
            );
        }
    }
    if ctx.access == AccessMode::Safe
        && !prompt_user_approval(
            ctx,
            &format!(
                "AST rewrite (structural fallback): {} file(s)",
                matched_files.len()
            ),
            &report,
        )
    {
        return "User rejected ast_grep rewrite in SAFE mode.".to_string();
    }

    for (f, prev, next) in matched_files.iter() {
        if let Err(e) = std::fs::write(f, next) {
            return format!("ast_grep rewrite failed on {f}: {e}");
        }
        ctx.undo_stack.push(UndoSnapshot {
            target: f.clone(),
            previous_content: Some(prev.clone()),
            description: "ast_grep".to_string(),
        });
        ctx.record_file_mtime(f);
    }
    format!(
        "Successfully rewrote {} match(es) in {} file(s) (native structural fallback):\n{}",
        total_matches,
        matched_files.len(),
        report
    )
}

/// `ast-grep` is the unambiguous binary name; `sg` is only trusted when it identifies as
/// ast-grep, because on Linux `sg` is usually shadow-utils' "switch group".
pub(crate) fn ast_grep_available() -> Option<&'static str> {
    static BIN: std::sync::LazyLock<Option<&'static str>> = std::sync::LazyLock::new(|| {
        ["ast-grep", "sg"].into_iter().find(|bin| {
            Command::new(bin)
                .arg("--version")
                .output()
                .map(|o| {
                    o.status.success() && String::from_utf8_lossy(&o.stdout).contains("ast-grep")
                })
                .unwrap_or(false)
        })
    });
    *BIN
}

/// `find` predicates that prune VCS/dependency/build trees (and dot-entries unless `hidden`)
/// without descending into them. `-mindepth 1` keeps an explicitly passed dot-directory root
/// (e.g. `~/.config` or `~/.claude-team-proxy`) searchable while still pruning nested dotfiles.
pub(crate) fn find_prune_expr(hidden: bool) -> String {
    if hidden {
        "-mindepth 1 \\( -name .git -o -name node_modules -o -name target -o -name dist \\) -prune -o -type f"
            .to_string()
    } else {
        "-mindepth 1 \\( -name .git -o -name node_modules -o -name target -o -name dist -o -name '.*' \\) -prune -o -type f"
            .to_string()
    }
}

/// Extra `grep` flags matching the rg branch: `-C n` for context and `--include` for a file
/// glob (grep matches basenames, so only the last path segment of the glob is used).
pub(crate) fn grep_fallback_flags(context_lines: usize, file_glob: &str, path: &str) -> String {
    let mut s = String::new();
    // rg skips dot-dirs by default. GNU grep also applies --exclude-dir to the start
    // directory itself, so only add it when the searched path is not a dot-path.
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if !last.starts_with('.') {
        s.push_str(" --exclude-dir='.*'");
    }
    if context_lines > 0 {
        s.push_str(&format!(" -C {context_lines}"));
    }
    let base = file_glob.trim().rsplit('/').next().unwrap_or("");
    if !base.is_empty() && base != "*" && base != "**" {
        s.push_str(&format!(" --include={}", shell_quote_remote_path(base)));
    }
    s
}

/// `find` filter equivalent to an rg-style glob. `-name` only sees the basename, so a
/// pattern with `/` (e.g. `**/*`, `src/*.rs`) must become `-path`, and a leading `**/`
/// just means "at any depth". Brace groups (e.g. `**/*.{py,txt}`) expand into a
/// parenthesised `\( ... -o ... \)` clause because `find` does not understand `{a,b}`,
/// and omitting `\( \)` breaks precedence with `-prune -o -type f ... -print`.
pub(crate) fn find_filter_expr(pattern: &str) -> String {
    let mut clauses: Vec<String> = Vec::new();
    for raw in expand_glob_braces(pattern.trim()) {
        let mut p = raw.trim();
        while let Some(rest) = p.strip_prefix("**/") {
            p = rest;
        }
        if p.is_empty() || p == "*" || p == "**" {
            return String::new();
        }
        let clause = if p.contains('/') {
            format!("-path {}", shell_quote_remote_path(&format!("*/{p}")))
        } else {
            format!("-name {}", shell_quote_remote_path(p))
        };
        if !clauses.contains(&clause) {
            clauses.push(clause);
        }
    }
    match clauses.len() {
        0 => String::new(),
        1 => clauses.into_iter().next().unwrap(),
        _ => format!("\\( {} \\)", clauses.join(" -o ")),
    }
}

#[cfg(test)]
mod glob_brace_tests {
    use super::*;
    use crate::spavn_engine::AgentPhase;
    use crate::tools::{AccessMode, ToolContext};
    use serde_json::json;

    #[test]
    fn expand_glob_braces_handles_single_multiple_and_nested_groups() {
        assert_eq!(
            expand_glob_braces("src/**/*.{ts,tsx}"),
            vec!["src/**/*.ts", "src/**/*.tsx"]
        );
        assert_eq!(
            expand_glob_braces("{src,app}/**/*.{ts,tsx}"),
            vec!["src/**/*.ts", "src/**/*.tsx", "app/**/*.ts", "app/**/*.tsx"]
        );
        assert_eq!(
            expand_glob_braces("src/*.{js,{ts,tsx}}"),
            vec!["src/*.js", "src/*.ts", "src/*.tsx"]
        );
        assert_eq!(expand_glob_braces("plain/*.rs"), vec!["plain/*.rs"]);
    }

    #[test]
    fn glob_pattern_matches_and_exec_glob_support_brace_expansion() {
        assert!(glob_pattern_matches(
            "src/**/*.{ts,tsx}",
            "src/screens/Home.tsx"
        ));
        assert!(glob_pattern_matches(
            "src/**/*.{ts,tsx}",
            "src/utils/api.ts"
        ));
        assert!(!glob_pattern_matches(
            "src/**/*.{ts,tsx}",
            "src/utils/api.js"
        ));

        let ws = std::env::temp_dir().join(format!("spavn-glob-brace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&ws);
        fs::create_dir_all(ws.join("src/screens")).unwrap();
        fs::create_dir_all(ws.join("src/utils")).unwrap();
        fs::write(
            ws.join("src/screens/Home.tsx"),
            "export const Home = () => null;\n",
        )
        .unwrap();
        fs::write(ws.join("src/utils/api.ts"), "export const x = 1;\n").unwrap();
        fs::write(ws.join("src/utils/ignore.js"), "module.exports = {};\n").unwrap();

        let mut ctx = ToolContext::new(
            AccessMode::Sovereign,
            "local".to_string(),
            ws.clone(),
            AgentPhase::Code,
        );
        let out = exec_glob(&mut ctx, &json!({ "pattern": "src/**/*.{ts,tsx}" }));
        assert!(out.contains("Home.tsx"), "expected Home.tsx in:\n{out}");
        assert!(out.contains("api.ts"), "expected api.ts in:\n{out}");
        assert!(
            !out.contains("ignore.js"),
            "did not expect ignore.js in:\n{out}"
        );

        let _ = fs::remove_dir_all(&ws);
    }
}

#[cfg(test)]
mod remote_fallback_tests {
    use super::find_filter_expr;

    #[test]
    fn clamp_search_lines_caps_line_count_and_column_width() {
        use super::{clamp_search_lines, SEARCH_MAX_COLUMNS, SEARCH_MAX_LINES};
        // Many short lines: the line ceiling wins.
        let many = (0..500)
            .map(|i| format!("f{i}.md:{i}:match"))
            .collect::<Vec<_>>()
            .join("\n");
        let clamped = clamp_search_lines(&many);
        assert_eq!(clamped.lines().count(), SEARCH_MAX_LINES);
        assert!(clamped.starts_with("f0.md:0:match"));

        // One pathological line (the 2.7 MB markdown table row that blew a session).
        let wide = "x".repeat(2_700_000);
        let one = clamp_search_lines(&wide);
        assert_eq!(one.chars().count(), SEARCH_MAX_COLUMNS + 1);
        assert!(one.ends_with('…'));

        // Short output passes through untouched so normal searches stay lossless.
        let short = "a.rs:1:fn main()\nb.rs:2:fn run()";
        assert_eq!(clamp_search_lines(short), short);
    }

    #[test]
    fn remote_search_result_separates_a_miss_from_a_failure() {
        use super::remote_search_result;
        // rg exits 1 on "no match", so empty stdout + exit 1 is a genuine miss…
        assert_eq!(
            remote_search_result("h", 1, "", "", false),
            "(no matches)".to_string()
        );
        // …while a transport/auth failure must not masquerade as one.
        let failed = remote_search_result("h", 255, "", "ssh: Could not resolve hostname h", false);
        assert!(failed.contains("Remote search failed"));
        assert!(failed.contains("Could not resolve hostname"));
        assert!(!failed.contains("(no matches)"));
        // A silent timeout says so instead of claiming there were no matches.
        assert!(remote_search_result("h", -1, "", "", true).contains("remote timeout"));
        // Partial output plus a timeout keeps the matches and appends the notice.
        let partial = remote_search_result("h", -1, "a.rs:1:hit", "", true);
        assert!(partial.starts_with("a.rs:1:hit"));
        assert!(partial.contains("limit reached"));
    }

    #[test]
    fn remote_search_command_guards_the_preview_flag() {
        use super::{remote_search_command, SEARCH_MAX_COLUMNS};
        let cmd = remote_search_command("fn main", "/repo", " -i", 0, "", false);
        // The flag is gated on the *remote* rg advertising it: an unknown flag makes rg exit 2
        // with empty stdout, which the caller can only report as a failed search.
        assert!(cmd.contains("rg --help 2>/dev/null | grep -q -- --max-columns-preview"));
        assert!(cmd.contains(&format!("--max-columns {} $rgp", SEARCH_MAX_COLUMNS)));
        assert!(
            cmd.contains("$rgp -i"),
            "the caller flags must still follow: {cmd}"
        );
        assert!(
            !cmd.contains(&format!("{} --max-columns-preview", SEARCH_MAX_COLUMNS)),
            "the preview flag must never be passed unconditionally: {cmd}"
        );
        // `rg`'s status has to survive the `head` cap, or exit 2 reads as "no matches".
        assert!(
            cmd.contains("echo $? > \"$st\""),
            "status must be parked: {cmd}"
        );
        assert!(
            cmd.contains("exit $rc"),
            "the parked status must become the exit code: {cmd}"
        );
        // The payload is handed to `ssh <host> <cmd>`, so it has to parse as POSIX sh.
        let parsed = std::process::Command::new(crate::config::bash_bin())
            .args(["-n", "-c", &cmd])
            .stdin(std::process::Stdio::null())
            .output()
            .expect("sh -n must be available on every Unix host");
        assert!(
            parsed.status.success(),
            "remote search payload is not valid sh: {}",
            String::from_utf8_lossy(&parsed.stderr)
        );
    }

    #[test]
    fn capped_remote_pipe_keeps_the_exit_status_and_the_cap() {
        use super::capped_remote_pipe;
        let run = |cmd: &str| {
            std::process::Command::new(crate::config::bash_bin())
                .args(["-c", &capped_remote_pipe(cmd, 5)])
                .output()
                .expect("sh")
        };
        // 0 = match, 1 = miss, 2 = failure: all three must reach the caller intact.
        for (cmd, want) in [
            ("printf 'a\\nb\\nc\\n'", 0),
            ("exit 1", 1),
            ("echo boom >&2; exit 2", 2),
        ] {
            let out = run(cmd);
            assert_eq!(out.status.code(), Some(want), "`{cmd}` lost its status");
        }
        // The cap still applies: ten lines in, five out, status untouched.
        let capped = run("seq 1 10");
        assert_eq!(capped.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&capped.stdout).lines().count(), 5);
    }

    #[test]
    fn remote_glob_excludes_vcs_and_build_trees() {
        // `rg --files -g '**/*'` overrides the gitignore *and* hidden filters, so without these
        // negations a `glob` over a project root listed `.git/objects/**` into the context.
        let args = super::remote_ignore_glob_args();
        for needle in ["!**/.git/**", "!**/node_modules/**", "!**/target/**"] {
            assert!(
                args.contains(&format!("-g '{needle}'")),
                "missing {needle} in {args}"
            );
        }
        assert!(
            !args.contains("??"),
            "every pattern must be shell-quoted: {args}"
        );
    }

    #[test]
    fn local_preview_probe_matches_the_installed_rg() {
        use super::{rg_binary, rg_supports_max_columns_preview};
        let Ok(help) = std::process::Command::new(rg_binary())
            .arg("--help")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        else {
            return;
        };
        if !help.status.success() {
            return; // no usable rg on this host: the tool falls back to the native walker
        }
        let advertised = String::from_utf8_lossy(&help.stdout).contains("--max-columns-preview");
        assert_eq!(
            rg_supports_max_columns_preview(),
            advertised,
            "the cached probe must agree with what this rg advertises"
        );
    }

    #[test]
    fn find_prune_and_grep_flags() {
        use super::{find_prune_expr, grep_fallback_flags};
        let shown = find_prune_expr(true);
        assert!(shown.starts_with("-mindepth 1 "));
        assert!(shown.contains("-name .git") && shown.contains("-name node_modules"));
        assert!(shown.contains("-prune -o -type f"));
        assert!(!shown.contains("-name '.*'"));
        let default_expr = find_prune_expr(false);
        assert!(default_expr.contains("-name '.*'") && default_expr.contains("-prune -o -type f"));
        let hid = " --exclude-dir='.*'";
        assert_eq!(grep_fallback_flags(0, "", "/repo"), hid);
        assert_eq!(grep_fallback_flags(0, "", "/home/u/.config"), "");
        assert_eq!(grep_fallback_flags(2, "", "/repo"), format!("{hid} -C 2"));
        let g = grep_fallback_flags(0, "src/**/*.rs", "/repo");
        assert!(g.contains(" --include=") && g.contains("*.rs") && !g.contains("src"));
        assert_eq!(grep_fallback_flags(0, "**/*", "/repo"), hid);
    }

    #[test]
    fn find_filter_handles_recursive_globs() {
        assert_eq!(find_filter_expr("**/*"), "");
        assert_eq!(find_filter_expr("*"), "");
        assert!(find_filter_expr("**/*.py").starts_with("-name "));
        assert!(find_filter_expr("**/*.py").contains("*.py"));
        assert!(find_filter_expr("*.html").starts_with("-name "));
        let p = find_filter_expr("src/**/*.rs");
        assert!(p.starts_with("-path ") && p.contains("*/src/**/*.rs"));
        let braced = find_filter_expr("**/*.{py,txt}");
        assert_eq!(braced, "\\( -name '*.py' -o -name '*.txt' \\)");
        let braced_path = find_filter_expr("{src,tests}/*.rs");
        assert_eq!(
            braced_path,
            "\\( -path '*/src/*.rs' -o -path '*/tests/*.rs' \\)"
        );
        assert_eq!(find_filter_expr("**/{*,py}"), "");
    }

    /// Live check of the remote fallbacks, no model involved. Run manually:
    /// `SPAVN_REMOTE_TEST_HOST=host SPAVN_REMOTE_TEST_DIR=/dir SPAVN_REMOTE_TEST_FILE=/dir/f
    ///  SPAVN_REMOTE_TEST_PATTERN="a|b" cargo test remote_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn remote_live_search_and_glob() {
        use crate::tools::ToolContext;
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let (host, dir, file, pat) = (
            env("SPAVN_REMOTE_TEST_HOST"),
            env("SPAVN_REMOTE_TEST_DIR"),
            env("SPAVN_REMOTE_TEST_FILE"),
            env("SPAVN_REMOTE_TEST_PATTERN"),
        );
        let mut ctx = ToolContext::new(
            crate::tools::AccessMode::Safe,
            "local".to_string(),
            std::env::temp_dir(),
            crate::spavn_engine::AgentPhase::Plan,
        );
        let s = super::exec_search(
            &mut ctx,
            &serde_json::json!({"path": format!("{host}:{file}"), "pattern": pat}),
        );
        println!("SEARCH>>>\n{s}");
        assert!(!s.contains("(no matches)"), "remote search found nothing");
        // A path that does not exist must be reported as a failure, not as a miss: `| head` used to
        // swallow rg's exit 2 and turn every broken search into "(no matches)".
        let bad = super::exec_search(
            &mut ctx,
            &serde_json::json!({"path": format!("{host}:{dir}/no-such-tree-zzz"), "pattern": pat}),
        );
        println!("SEARCH_BAD>>>\n{bad}");
        assert!(
            bad.contains("Remote search failed"),
            "a broken remote path must not masquerade as a miss: {bad}"
        );
        let g = super::exec_glob(
            &mut ctx,
            &serde_json::json!({"path": format!("{host}:{dir}"), "pattern": "**/*"}),
        );
        println!("GLOB>>>\n{g}");
        assert!(!g.contains("(no files match"), "remote glob found nothing");
    }
}
