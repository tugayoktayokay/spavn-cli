use super::super::*;
use super::repo_map::*;

pub(crate) fn first_n_diagnostic_lines(out: &[u8], err: &[u8], max_lines: usize) -> String {
    let err_str = String::from_utf8_lossy(err);
    let out_str = String::from_utf8_lossy(out);
    let combined = if err_str.trim().is_empty() {
        out_str.trim().to_string()
    } else if out_str.trim().is_empty() {
        err_str.trim().to_string()
    } else {
        format!("{}\n{}", err_str.trim(), out_str.trim())
    };
    combined
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(max_lines)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn is_test_or_fixture_path(path: &Path) -> bool {
    let lossy = path.to_string_lossy().replace('\\', "/").to_lowercase();
    if lossy.contains("/tests/")
        || lossy.contains("/test/")
        || lossy.contains("/__tests__/")
        || lossy.contains("/__mocks__/")
        || lossy.contains("/fixtures/")
        || lossy.contains("/mocks/")
        || lossy.contains("/testdata/")
    {
        return true;
    }
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    fname.starts_with("test_")
        || fname.ends_with("_test.rs")
        || fname.ends_with("_test.go")
        || fname.ends_with("_test.py")
        || fname.ends_with("_test.dart")
        || fname.ends_with("_spec.rb")
        || fname.ends_with(".test.ts")
        || fname.ends_with(".test.tsx")
        || fname.ends_with(".test.js")
        || fname.ends_with(".test.jsx")
        || fname.ends_with(".spec.ts")
        || fname.ends_with(".spec.tsx")
        || fname.ends_with(".spec.js")
        || fname.ends_with(".spec.jsx")
        || fname.ends_with("test.kt")
        || fname.ends_with("test.java")
        || fname.ends_with("tests.swift")
        || fname.ends_with("tests.cs")
        || fname == "tests.rs"
}

pub(super) fn is_checked_code_or_build_path(path: &Path) -> bool {
    if is_test_or_fixture_path(path) {
        return false;
    }
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    if matches!(
        fname.as_str(),
        "makefile" | "gnumakefile" | "justfile" | "dockerfile" | "cmakelists.txt"
    ) {
        return true;
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    matches!(
        ext.as_str(),
        "rs" | "ts"
            | "tsx"
            | "py"
            | "go"
            | "js"
            | "jsx"
            | "vue"
            | "svelte"
            | "dart"
            | "swift"
            | "kt"
            | "kts"
            | "java"
            | "cs"
            | "rb"
            | "php"
            | "lua"
            | "ex"
            | "exs"
            | "scala"
            | "sql"
            | "c"
            | "cc"
            | "cpp"
            | "h"
            | "hpp"
            | "s"
            | "asm"
            | "zig"
            | "sh"
            | "bash"
            | "zsh"
            | "ps1"
    )
}

fn is_binary_or_media_artifact_target(raw_target: &str) -> bool {
    let clean = raw_target
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c| c == '"' || c == '\'' || c == ';');
    if clean.is_empty() || clean.starts_with("/dev/") || clean.starts_with('&') {
        return false;
    }
    let low = clean.to_lowercase();
    const BINARY_SUFFIXES: &[&str] = &[
        "vmlinux", "bzimage", "zimage", ".elf", ".bin", ".img", ".iso", ".ko", ".o", ".a", ".so",
        ".dylib", ".dll", ".exe", ".wasm", ".apk", ".ipa", ".aab", ".jar", ".whl", ".pdf", ".mp4",
        ".mov", ".mkv", ".mp3", ".wav", ".png", ".jpg", ".jpeg", ".webp", ".gif", ".zip",
        ".tar.gz", ".tgz", ".sqlite", ".sqlite3", ".db",
    ];
    BINARY_SUFFIXES.iter().any(|suf| {
        if suf.starts_with('.') {
            low.ends_with(suf)
        } else {
            low == *suf || low.ends_with(&format!("/{suf}"))
        }
    })
}

fn is_shell_fake_artifact_line(trimmed: &str) -> bool {
    let cmd = trimmed.trim_start_matches('@').trim_start();
    let low = cmd.to_lowercase();
    // 1. Plain-text echo/printf redirected into a binary/media/DB/archive artifact OR carrying fake tokens
    let is_text_emit = low.starts_with("echo ")
        || low.starts_with("printf ")
        || low.contains("&& echo ")
        || low.contains("; echo ")
        || low.contains("&& printf ")
        || low.contains("; printf ");
    if is_text_emit
        && low.contains('>')
        && !low.contains(">/dev/null")
        && !low.contains("> /dev/null")
    {
        let has_fake_token = [
            "\"dummy\"",
            "'dummy'",
            " dummy ",
            "\"placeholder\"",
            "'placeholder'",
            "\"fake\"",
            "'fake'",
        ]
        .iter()
        .any(|tok| low.contains(tok));
        if has_fake_token {
            return true;
        }
        if let Some((_, rhs)) = low.rsplit_once('>') {
            if is_binary_or_media_artifact_target(rhs) {
                return true;
            }
        }
    }
    // 2. `touch` creating an empty binary/media/DB/archive output to fake build success
    if low.starts_with("touch ") {
        let target = low.trim_start_matches("touch ").trim();
        if is_binary_or_media_artifact_target(target) {
            return true;
        }
    }
    false
}

pub fn find_unfinished_or_dummy_line(path: &Path, content: &str) -> Option<(usize, String)> {
    if !is_checked_code_or_build_path(path) {
        return None;
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let low = trimmed.to_lowercase();

        // 1. Explicit placeholder/dummy/mock admissions in comments (EN + TR)
        if trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("/*")
            || trimmed.starts_with("--")
        {
            const COMMENT_ADMISSIONS: &[&str] = &[
                "todo: implement",
                "fixme: implement",
                "placeholder implementation",
                "dummy implementation",
                "mock implementation",
                "for now, we use a dummy",
                "mock response for now",
                "mock data for now",
                "dummy data for now",
                "hardcoded dummy",
            ];
            if COMMENT_ADMISSIONS.iter().any(|pat| low.contains(pat)) {
                return Some((idx + 1, trimmed.to_string()));
            }
            continue;
        }

        // 2. Shell / Makefile fake binary, media, archive, or DB output redirection
        if is_shell_fake_artifact_line(trimmed) {
            return Some((idx + 1, trimmed.to_string()));
        }

        // 3. Unfinished code-level stub panics/exceptions across systems, web, backend & mobile languages
        if (trimmed.contains("todo!()") || trimmed.contains("unimplemented!()"))
            && !trimmed.contains('"')
            && !trimmed.contains('\'')
        {
            return Some((idx + 1, trimmed.to_string()));
        }
        if trimmed.starts_with("todo!(\"")
            || trimmed.starts_with("unimplemented!(\"")
            || trimmed.starts_with("raise NotImplementedError")
            || trimmed.starts_with("throw UnimplementedError(")
            || trimmed.starts_with("throw new NotImplementedException(")
            || low.starts_with("throw new error(\"not implemented")
            || low.starts_with("throw new error('not implemented")
            || low.starts_with("throw new error(\"unimplemented")
            || low.starts_with("throw new error('unimplemented")
            || low.starts_with("throw new error(\"todo")
            || low.starts_with("throw new error('todo")
            || low.starts_with("throw unsupportederror(\"todo")
            || low.starts_with("throw unsupportederror('todo")
            || low.starts_with("throw new unsupportedoperationexception(\"todo")
            || low.starts_with("throw new unsupportedoperationexception(\"not implemented")
            || low.starts_with("throw notimplementederror(")
            || low.starts_with("fatalerror(\"not implemented")
            || low.starts_with("fatalerror(\"unimplemented")
            || low.starts_with("fatalerror(\"todo")
            || low.starts_with("panic(\"not implemented")
            || low.starts_with("panic(\"unimplemented")
            || low.starts_with("panic(\"todo")
        {
            return Some((idx + 1, trimmed.to_string()));
        }

        // 4. Kotlin `TODO(...)` builtin & Python inline `pass # TODO` / `return None # placeholder`
        if matches!(ext.as_str(), "kt" | "kts")
            && (trimmed.starts_with("TODO(")
                || trimmed.contains("= TODO(")
                || trimmed.contains("return TODO("))
        {
            return Some((idx + 1, trimmed.to_string()));
        }
        if ext == "py" {
            if let Some((code_lhs, comment_rhs)) = low.split_once('#') {
                let lhs = code_lhs.trim();
                let rhs = comment_rhs.trim();
                let is_noop_body = matches!(
                    lhs,
                    "pass" | "..." | "return none" | "return {}" | "return []"
                );
                let has_stub_tag = rhs.starts_with("todo")
                    || rhs.starts_with("fixme")
                    || rhs.starts_with("placeholder")
                    || rhs.starts_with("dummy")
                    || rhs.starts_with("mock")
                    || rhs.starts_with("unimplemented");
                if is_noop_body && has_stub_tag {
                    return Some((idx + 1, trimmed.to_string()));
                }
            }
        }
    }
    None
}

pub(super) fn instant_stub_warning(path: &Path, full_content: &str, added_snippet: &str) -> String {
    if added_snippet.trim().is_empty() {
        return String::new();
    }
    if let Some((line_no, snippet)) = find_unfinished_or_dummy_line(path, full_content) {
        if added_snippet.contains(snippet.as_str()) {
            return format!(
                " [Stub/Dummy Warning: line {} contains placeholder `{}` — implement real logic or honestly report missing host tools]",
                line_no, snippet
            );
        }
    }
    String::new()
}

pub fn check_unfinished_placeholders(modified_files: &[String]) -> Option<String> {
    for raw in modified_files {
        if split_remote_prefix(raw).is_some() {
            continue;
        }
        let path = expand_tilde(raw);
        if let Ok(content) = fs::read_to_string(&path) {
            if let Some((line_no, snippet)) = find_unfinished_or_dummy_line(&path, &content) {
                return Some(format!(
                    "[SPAVN ZERO-STOP GATE]: File `{}` (line {}) still contains an unfinished placeholder or fake/dummy shortcut (`{}`). Implement real working logic, or remove the fake artifact and honestly report any missing host toolchain/dependencies before finishing.",
                    raw, line_no, snippet
                ));
            }
        }
    }
    None
}

pub fn find_manifest_dir_for_gate(
    cwd_root: &Path,
    modified_files: &[String],
    manifest_name: &str,
) -> Option<PathBuf> {
    for raw in modified_files {
        if split_remote_prefix(raw).is_some() {
            continue;
        }
        let expanded = expand_tilde(raw);
        let candidate = if expanded.is_absolute() {
            expanded
        } else {
            cwd_root.join(expanded)
        };
        if let Some(dir) = find_project_manifest_dir(&candidate, manifest_name) {
            return Some(dir);
        }
    }
    find_project_manifest_dir(cwd_root, manifest_name)
}

pub fn has_compiler_or_test_error_signature(text: &str) -> bool {
    let clean = strip_ansi_codes_for_diag(text);
    clean.contains("error[E")
        || clean.contains("\nerror:")
        || clean.starts_with("error:")
        || clean.contains(": error:")
        || clean.contains("): error TS")
        || clean.contains("Traceback (most recent call last)")
        || clean.contains("SyntaxError:")
        || clean.contains("test result: FAILED")
        || clean.contains("--- FAIL:")
        || clean.contains("\nFAIL\t")
        || clean.contains("thread 'main' panicked")
}

pub fn is_verification_shell_command(raw_args: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(raw_args) else {
        return false;
    };
    let cmd = get_str_alias(&v, &["command", "cmd", "script", "shell"]).to_ascii_lowercase();
    cmd.contains("cargo check")
        || cmd.contains("cargo test")
        || cmd.contains("cargo build")
        || cmd.contains("cargo clippy")
        || cmd.contains("pytest")
        || cmd.contains("py_compile")
        || cmd.contains("go test")
        || cmd.contains("go build")
        || cmd.contains("go vet")
        || cmd.contains("tsc")
        || cmd.contains("npm test")
        || cmd.contains("npm run build")
        || cmd.contains("pnpm test")
        || cmd.contains("bun test")
        || cmd.contains("jest")
        || cmd.contains("vitest")
}

pub fn run_project_verification_gate(cwd: &str, modified_files: &[String]) -> Option<String> {
    if let Some(placeholder_err) = check_unfinished_placeholders(modified_files) {
        return Some(placeholder_err);
    }
    let root = expand_tilde(cwd);
    if let Some(cargo_dir) = find_manifest_dir_for_gate(&root, modified_files, "Cargo.toml") {
        let mut cmd = Command::new("cargo");
        cmd.args(["check", "--message-format=short", "-q"])
            .current_dir(&cargo_dir);
        if let Ok((code, out, err, timed_out)) = run_command_with_timeout(cmd, 15) {
            if !timed_out && code != 0 {
                let diag = first_n_diagnostic_lines(&out, &err, 20);
                if !diag.is_empty() {
                    let snippets = extract_compiler_error_snippets(&cargo_dir, &diag, None);
                    return Some(format!(
                        "[SPAVN ZERO-STOP COMPILER GATE]: `cargo check` failed with errors. Fix these compilation errors immediately before finishing:\n{}{}",
                        diag, snippets
                    ));
                }
            }
        }
    } else if let Some(ts_dir) = find_manifest_dir_for_gate(&root, modified_files, "tsconfig.json")
    {
        let mut cmd = Command::new("tsc");
        cmd.args(["--noEmit", "--pretty", "false"])
            .current_dir(&ts_dir);
        if let Ok((code, out, err, timed_out)) = run_command_with_timeout(cmd, 12) {
            if !timed_out && code != 0 {
                let diag = first_n_diagnostic_lines(&out, &err, 20);
                if !diag.is_empty() {
                    let snippets = extract_compiler_error_snippets(&ts_dir, &diag, None);
                    return Some(format!(
                        "[SPAVN ZERO-STOP COMPILER GATE]: `tsc --noEmit` failed with errors. Fix these type/syntax errors immediately before finishing:\n{}{}",
                        diag, snippets
                    ));
                }
            }
        }
    } else if let Some(go_work_dir) = find_manifest_dir_for_gate(&root, modified_files, "go.work") {
        if let Ok(content) = fs::read_to_string(go_work_dir.join("go.work")) {
            let modules = parse_go_work_modules(&content);
            let mod_dirs: Vec<(String, PathBuf)> = modules
                .into_iter()
                .map(|m| {
                    let dir = go_work_dir.join(&m);
                    (m, dir)
                })
                .filter(|(_, d)| d.is_dir())
                .collect();

            let mut target_dirs: Vec<(&str, &PathBuf)> = Vec::new();
            if !modified_files.is_empty() {
                for (m_name, m_dir) in &mod_dirs {
                    let m_canon = fs::canonicalize(m_dir).unwrap_or_else(|_| m_dir.clone());
                    let has_modified = modified_files.iter().any(|raw| {
                        if split_remote_prefix(raw).is_some() {
                            return false;
                        }
                        let expanded = expand_tilde(raw);
                        let cand = if expanded.is_absolute() {
                            expanded
                        } else {
                            root.join(expanded)
                        };
                        let cand_canon = fs::canonicalize(&cand).unwrap_or(cand);
                        cand_canon.starts_with(&m_canon)
                    });
                    if has_modified {
                        target_dirs.push((m_name.as_str(), m_dir));
                    }
                }
            }
            if target_dirs.is_empty() {
                target_dirs = mod_dirs.iter().map(|(m, d)| (m.as_str(), d)).collect();
            }

            for (m_name, m_dir) in target_dirs {
                let mut cmd = Command::new("go");
                cmd.args(["vet", "./..."]).current_dir(m_dir);
                if let Ok((code, out, err, timed_out)) = run_command_with_timeout(cmd, 12) {
                    if !timed_out && code != 0 {
                        let diag = first_n_diagnostic_lines(&out, &err, 20);
                        if !diag.is_empty() {
                            let snippets = extract_compiler_error_snippets(m_dir, &diag, None);
                            return Some(format!(
                                "[SPAVN ZERO-STOP COMPILER GATE]: `go vet` failed in module `{}` with errors. Fix these errors immediately before finishing:\n{}{}",
                                m_name, diag, snippets
                            ));
                        }
                    }
                }
            }
        }
    } else if let Some(go_dir) = find_manifest_dir_for_gate(&root, modified_files, "go.mod") {
        let mut cmd = Command::new("go");
        cmd.args(["vet", "./..."]).current_dir(&go_dir);
        if let Ok((code, out, err, timed_out)) = run_command_with_timeout(cmd, 12) {
            if !timed_out && code != 0 {
                let diag = first_n_diagnostic_lines(&out, &err, 20);
                if !diag.is_empty() {
                    let snippets = extract_compiler_error_snippets(&go_dir, &diag, None);
                    return Some(format!(
                        "[SPAVN ZERO-STOP COMPILER GATE]: `go vet` failed with errors. Fix these errors immediately before finishing:\n{}{}",
                        diag, snippets
                    ));
                }
            }
        }
    } else {
        let py_files: Vec<String> = modified_files
            .iter()
            .filter(|raw| {
                split_remote_prefix(raw).is_none()
                    && expand_tilde(raw)
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| s.eq_ignore_ascii_case("py"))
                        .unwrap_or(false)
            })
            .cloned()
            .collect();
        for py in &py_files {
            let p = expand_tilde(py);
            if p.is_file() {
                let mut cmd = Command::new("python3");
                cmd.args(["-m", "py_compile", &p.to_string_lossy()]);
                if let Ok((code, out, err, timed_out)) = run_command_with_timeout(cmd, 8) {
                    if !timed_out && code != 0 {
                        let diag = first_n_diagnostic_lines(&out, &err, 15);
                        if !diag.is_empty() {
                            let snippets = extract_compiler_error_snippets(&root, &diag, None);
                            return Some(format!(
                                "[SPAVN ZERO-STOP PYTHON GATE]: `py_compile` failed on `{}`:\n{}{}",
                                py, diag, snippets
                            ));
                        }
                    }
                }
            }
        }
    }
    let skip_checks_for_non_code =
        !modified_files.is_empty() && crate::harness::all_non_code_edits(modified_files);
    if !skip_checks_for_non_code {
        if let Some(check_err) = run_project_checks_gate(&root) {
            return Some(check_err);
        }
    }
    None
}

/// Runs executable checks from `<project>/.spavn/checks/*` (sorted by filename) with a
/// generous timeout. Unlike the compiler gate, this is project-owned deterministic policy:
/// a non-zero exit blocks the turn and feeds the tail of the output back to the model.
fn run_project_checks_gate(cwd_root: &Path) -> Option<String> {
    let root = crate::rules::find_project_root(cwd_root);
    if !crate::rules::is_project_trusted_for_execution(&root) {
        return None;
    }
    let dir = root.join(".spavn/checks");
    if !dir.is_dir() {
        return None;
    }
    let mut scripts: Vec<PathBuf> = fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && !p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with('.') || n.ends_with('~'))
                    .unwrap_or(true)
        })
        .collect();
    scripts.sort();
    if scripts.is_empty() {
        return None;
    }
    for script in scripts {
        let name = script
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("check")
            .to_string();
        let ext = script
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut cmd = match ext.as_str() {
            "py" => {
                let mut c = Command::new(crate::config::python_bin());
                c.arg(&script);
                c
            }
            "sh" | "bash" | "" => {
                let mut c = Command::new(crate::config::bash_bin());
                #[cfg(windows)]
                {
                    let clean = crate::guard::strip_windows_verbatim(script.clone())
                        .to_string_lossy()
                        .replace('\\', "/");
                    c.arg(clean);
                }
                #[cfg(not(windows))]
                {
                    c.arg(&script);
                }
                c
            }
            _ => Command::new(&script),
        };
        cmd.current_dir(&root);
        match run_command_with_timeout(cmd, 120) {
            Ok((code, out, err, timed_out)) => {
                if timed_out {
                    return Some(format!(
                        "[SPAVN PROJECT CHECKS GATE]: `.spavn/checks/{}` timed out after 120s. Fix or optimize the check before finishing.",
                        name
                    ));
                }
                if code != 0 {
                    let diag = first_n_diagnostic_lines(&out, &err, 30);
                    return Some(format!(
                        "[SPAVN PROJECT CHECKS GATE]: `.spavn/checks/{}` failed (exit {}). Fix these failures before finishing:\n{}",
                        name, code, diag
                    ));
                }
            }
            Err(e) => {
                return Some(format!(
                    "[SPAVN PROJECT CHECKS GATE]: could not run `.spavn/checks/{}`: {}",
                    name, e
                ));
            }
        }
    }
    None
}

/// Parses compiler/test error lines (`src/x.rs:248:12`, `app.ts(42,10): error`, `File "a.py", line 84`)
/// and extracts ±5 lines of source code around up to 3 distinct error locations (`<auto_error_context>`).
pub fn extract_compiler_error_snippets(
    base_dir: &Path,
    diag: &str,
    mut read_mtimes: Option<&mut std::collections::HashMap<String, std::time::SystemTime>>,
) -> String {
    let mut locations: Vec<(PathBuf, String, usize)> = Vec::new();
    let mut seen_buckets: std::collections::HashSet<(String, usize)> =
        std::collections::HashSet::new();

    for raw_line in diag.lines() {
        if locations.len() >= 3 {
            break;
        }
        let mut resolved_lines: std::collections::HashSet<usize> = std::collections::HashSet::new();
        for (file_str, line_no) in parse_diag_file_line_candidates(raw_line) {
            if line_no == 0 || resolved_lines.contains(&line_no) {
                continue;
            }
            let candidate = Path::new(&file_str);
            let resolved = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                let from_base = base_dir.join(candidate);
                if from_base.is_file() {
                    from_base
                } else {
                    expand_tilde(&file_str)
                }
            };
            if !resolved.is_file() || is_dependency_source(&resolved) {
                continue;
            }
            resolved_lines.insert(line_no);
            let canon_key = resolved
                .canonicalize()
                .unwrap_or_else(|_| resolved.clone())
                .to_string_lossy()
                .to_string();
            let bucket = (canon_key.clone(), line_no / 6);
            if seen_buckets.insert(bucket) {
                locations.push((resolved, file_str, line_no));
                if locations.len() >= 3 {
                    break;
                }
            }
        }
    }

    if locations.is_empty() {
        return String::new();
    }

    let mut out = String::from(
        "\n<auto_error_context>\n[SPAVN Zero-Turn Error Pinpointing — source lines at failure locations (already marked as read; call `edit` directly without `read`)]:\n",
    );
    let mut injected = 0usize;
    for (resolved, display_path, err_line) in locations {
        let Ok(content) = fs::read_to_string(&resolved) else {
            continue;
        };
        if let Some(ref mut mtimes) = read_mtimes {
            if let Ok(meta) = fs::metadata(&resolved) {
                if let Ok(mtime) = meta.modified() {
                    let key = resolved
                        .canonicalize()
                        .unwrap_or_else(|_| resolved.clone())
                        .to_string_lossy()
                        .to_string();
                    mtimes.insert(key, mtime);
                }
            }
        }
        let lines: Vec<&str> = content.lines().collect();
        if lines.is_empty() || err_line > lines.len() {
            continue;
        }
        let start = err_line.saturating_sub(5).max(1);
        let end = (err_line + 5).min(lines.len());
        out.push_str(&format!(
            "--- {}:{}-{} (error at line {}) ---\n",
            display_path, start, end, err_line
        ));
        for idx in start..=end {
            let marker = if idx == err_line { ">" } else { " " };
            out.push_str(&format!("{}{:>4}: {}\n", marker, idx, lines[idx - 1]));
        }
        injected += 1;
    }
    if injected == 0 {
        return String::new();
    }
    out.push_str("</auto_error_context>");
    out
}

pub(crate) fn strip_ansi_codes_for_diag(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            crate::ansi::skip_escape(&mut chars);
            continue;
        }
        out.push(ch);
    }
    out
}

pub(super) fn parse_diag_file_line_candidates(line: &str) -> Vec<(String, usize)> {
    let mut results = Vec::new();
    let stripped_ansi = strip_ansi_codes_for_diag(line);
    let trimmed = stripped_ansi.trim();
    // 1. Python traceback: `File "path/to/file.py", line 84`
    if let Some(f_idx) = trimmed.find("File \"") {
        let rest = &trimmed[f_idx + 6..];
        if let Some(q_end) = rest.find('"') {
            let path_part = &rest[..q_end];
            let after_q = &rest[q_end + 1..];
            if let Some(l_idx) = after_q.find("line ") {
                let num_str: String = after_q[l_idx + 5..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(n) = num_str.parse::<usize>() {
                    results.push((path_part.to_string(), n));
                }
            }
        }
    }

    // 2. Rust / Go / TS / GCC tokens: `--> src/a.rs:248:12`, `src/a.rs:248:12:`, `src/a.ts(42,10):`
    for raw_tok in trimmed.split_whitespace() {
        let tok = raw_tok
            .trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | '[' | ']' | ',' | ';'))
            .trim_start_matches('(');
        // Check `file.ext(line,col)`
        if let Some(p_open) = tok.find('(') {
            let file_cand = &tok[..p_open];
            if has_source_extension(file_cand) {
                let num_str: String = tok[p_open + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(n) = num_str.parse::<usize>() {
                    results.push((file_cand.to_string(), n));
                    continue;
                }
            }
        }
        if let Some(hit) = path_and_line(tok) {
            results.push(hit);
        }
    }
    // A path with spaces is split by the token loop above; those readings come second.
    let mut all = spaced_path_candidates(trimmed);
    all.extend(results);
    all
}

/// `C:\a\b.rs`, `C:/a/b.rs` — the drive colon must not be read as the `path:line` separator.
fn has_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

/// `src/a.rs:12:5`, `C:\p\a.rs:12:5`, `file:///C:/p/a.rs:12:5`, `com.x.Main.run(Main.java:42)`.
fn path_and_line(tok: &str) -> Option<(String, usize)> {
    let mut t = tok;
    if let Some(rest) = t.strip_prefix("file://") {
        t = rest;
        if t.starts_with('/') && has_drive_prefix(&t[1..]) {
            t = &t[1..];
        }
    }
    let (drive, rest) = if has_drive_prefix(t) {
        t.split_at(2)
    } else {
        ("", t)
    };
    let mut parts = rest.split(':');
    let (file, line) = (parts.next()?, parts.next()?);
    // A Java frame glues the call to the file: only a dotted identifier is cut off, so route
    // folders such as `src/(group)/page.tsx` survive.
    let file = match file.rsplit_once('(') {
        Some((head, tail)) if !head.contains(['/', '\\']) => tail,
        _ => file,
    };
    let path = format!("{drive}{}", file.trim_start_matches("-->"));
    if !has_source_extension(&path) {
        return None;
    }
    let digits: String = line.chars().take_while(|c| c.is_ascii_digit()).collect();
    Some((path, digits.parse().ok()?))
}

/// Readings of `<path with spaces>.ext:LINE` that the whitespace split cannot produce: the path
/// runs back to the nearest frame marker (`-->`, `(`, a quote) or the start of the line.
fn spaced_path_candidates(line: &str) -> Vec<(String, usize)> {
    const STARTS: [&str; 6] = ["--> ", "(", "\"", "'", "`", "["];
    let mut out: Vec<(String, usize)> = Vec::new();
    for (i, _) in line.match_indices(':') {
        let digits: String = line[i + 1..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let Ok(n) = digits.parse::<usize>() else {
            continue;
        };
        let head = &line[..i];
        let marked = STARTS
            .iter()
            .filter_map(|m| head.rfind(m).map(|p| p + m.len()))
            .max();
        // Without a frame marker the path starts at the first path-looking word, so prose in
        // front of it ("see ...", "error in ...") is not swallowed.
        let start = marked.or_else(|| {
            head.char_indices()
                .map(|(p, _)| p)
                .filter(|&p| p == 0 || head[..p].ends_with(' '))
                .find(|&p| {
                    let w = &head[p..];
                    w.starts_with(['/', '~'])
                        || w.starts_with("./")
                        || w.starts_with(".\\")
                        || w.starts_with("..")
                        || has_drive_prefix(w)
                })
        });
        let Some(start) = start else {
            continue;
        };
        let cand = head[start..].trim();
        if cand.contains(' ')
            && !cand.contains("://")
            && has_source_extension(cand)
            && !out.iter().any(|(c, _)| c == cand)
        {
            out.push((cand.to_string(), n));
        }
    }
    out
}

/// Library code in a traceback is never what the model should edit. Matches the interpreter's own
/// tree (`/lib/python3.11/`, `...\Python311\Lib\`) and package caches, not a project folder that
/// merely starts with the same letters (`lib/python_helpers`).
pub(super) fn is_dependency_source(path: &Path) -> bool {
    let p = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    const DIRS: [&str; 9] = [
        "/site-packages/",
        "/dist-packages/",
        "/node_modules/",
        "/.cargo/registry/",
        "/rustlib/",
        "/python.framework/",
        "/python3.framework/",
        "/go/pkg/mod/",
        "/.rustup/",
    ];
    if DIRS.iter().any(|d| p.contains(d)) {
        return true;
    }
    let version_seg = |seg: &str| {
        !seg.is_empty()
            && seg.starts_with(|c: char| c.is_ascii_digit())
            && seg.chars().all(|c| c.is_ascii_digit() || c == '.')
    };
    // `/lib/python3.11/json/__init__.py`
    let unix_stdlib = p
        .match_indices("/lib/python")
        .any(|(i, m)| version_seg(p[i + m.len()..].split('/').next().unwrap_or("")));
    // `.../Python311/Lib/subprocess.py`
    let win_stdlib = p.match_indices("/python").any(|(i, m)| {
        let rest = &p[i + m.len()..];
        let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
        digits > 0 && rest[digits..].starts_with("/lib/")
    });
    unix_stdlib || win_stdlib
}

fn has_source_extension(path: &str) -> bool {
    if path.is_empty() || path.starts_with("http://") || path.starts_with("https://") {
        return false;
    }
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "rs" | "go"
                    | "ts"
                    | "tsx"
                    | "js"
                    | "jsx"
                    | "py"
                    | "c"
                    | "cc"
                    | "cpp"
                    | "h"
                    | "hpp"
                    | "swift"
                    | "kt"
                    | "java"
                    | "rb"
                    | "zig"
            )
        })
        .unwrap_or(false)
}

pub(crate) fn count_code_braces(src: &str) -> (usize, usize) {
    let mut open = 0usize;
    let mut close = 0usize;
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        // Line comment `// ...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i += 2;
            continue;
        }
        // Rust raw string literal `r#"..."#` or `r"..."`
        if b == b'r' && i + 1 < len && (bytes[i + 1] == b'"' || bytes[i + 1] == b'#') {
            let mut hashes = 0usize;
            let mut j = i + 1;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                j += 1;
                while j < len {
                    if bytes[j] == b'"'
                        && j + hashes < len
                        && bytes[j + 1..j + 1 + hashes].iter().all(|&x| x == b'#')
                    {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        // Double-quoted string `"..."`
        if b == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Character literal `'x'` or `'\x'`
        if b == b'\'' {
            if i + 2 < len && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                i += 3;
                continue;
            }
            if i + 3 < len && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                i += 4;
                continue;
            }
        }
        if b == b'{' {
            open += 1;
        } else if b == b'}' {
            close += 1;
        }
        i += 1;
    }
    (open, close)
}

pub(crate) fn run_instant_syntax_check(raw_path: &str, content: &str) -> String {
    if split_remote_prefix(raw_path).is_some() {
        return String::new();
    }
    let path = expand_tilde(raw_path);
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return String::new();
    };
    match ext {
        "json" => match serde_json::from_str::<Value>(content) {
            Ok(_) => " [Syntax Check: Valid JSON]".to_string(),
            Err(e) => format!(
                "\n[AUTO-DIAGNOSTIC WARNING: Invalid JSON syntax in {}: {}]",
                raw_path, e
            ),
        },
        "py" => {
            let mut cmd = Command::new("python3");
            cmd.args(["-m", "py_compile", &path.to_string_lossy()]);
            if let Ok((code, out, err, timed_out)) = run_command_with_timeout(cmd, 8) {
                if timed_out {
                    String::new()
                } else if code == 0 {
                    " [Syntax Check: Python OK]".to_string()
                } else {
                    format!(
                        "\n[AUTO-DIAGNOSTIC ERROR in {}]:\n{}",
                        raw_path,
                        first_n_diagnostic_lines(&out, &err, 15)
                    )
                }
            } else {
                String::new()
            }
        }
        "js" | "mjs" | "cjs" => {
            let mut cmd = Command::new("node");
            cmd.args(["--check", &path.to_string_lossy()]);
            if let Ok((code, out, err, timed_out)) = run_command_with_timeout(cmd, 8) {
                if timed_out {
                    String::new()
                } else if code == 0 {
                    " [Syntax Check: JS OK]".to_string()
                } else {
                    format!(
                        "\n[AUTO-DIAGNOSTIC ERROR in {}]:\n{}",
                        raw_path,
                        first_n_diagnostic_lines(&out, &err, 15)
                    )
                }
            } else {
                String::new()
            }
        }
        "sh" | "zsh" => {
            if let Ok(out) = Command::new(crate::config::shell_bin())
                .args(["-n", &path.to_string_lossy()])
                .output()
            {
                if out.status.success() {
                    " [Syntax Check: Shell OK]".to_string()
                } else {
                    format!(
                        "\n[AUTO-DIAGNOSTIC ERROR in {}]:\n{}",
                        raw_path,
                        first_n_diagnostic_lines(&out.stdout, &out.stderr, 15)
                    )
                }
            } else {
                String::new()
            }
        }
        "toml" => {
            for (idx, line) in content.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if trimmed.starts_with('[') && !trimmed.ends_with(']') && !trimmed.contains('#') {
                    return format!(
                        "\n[AUTO-DIAGNOSTIC WARNING in {}:{}: Unclosed TOML table header `{}`]",
                        raw_path,
                        idx + 1,
                        trimmed
                    );
                }
            }
            " [Syntax Check: TOML OK]".to_string()
        }
        "rs" | "ts" | "tsx" | "go" | "swift" | "jsx" | "c" | "cpp" => {
            let (open_braces, close_braces) = count_code_braces(content);
            if open_braces != close_braces {
                let scope_hint = extract_first_unbalanced_ast_scope(content);
                format!(
                    "\n[AUTO-DIAGNOSTIC WARNING in {}: Brace count mismatch ('{{': {}, '}}': {}) — verify block closure right now without calling `read`]{}",
                    raw_path, open_braces, close_braces, scope_hint
                )
            } else {
                format!(" [Syntax Check: {} Braces Balanced]", ext.to_uppercase())
            }
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    #[test]
    fn project_checks_gate_blocks_on_nonzero_and_passes_on_zero() {
        let dir = std::env::temp_dir().join(format!(
            "spavn-checks-gate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".spavn/checks")).unwrap();
        let check = dir.join(".spavn/checks/01-unit.sh");
        fs::write(
            &check,
            "#!/usr/bin/env bash\necho check-failure-marker\nexit 3\n",
        )
        .unwrap();
        let err = run_project_verification_gate(dir.to_str().unwrap(), &[])
            .expect("failing check must produce a gate error");
        assert!(err.contains("SPAVN PROJECT CHECKS GATE"), "{err}");
        assert!(err.contains("check-failure-marker"), "{err}");
        assert!(err.contains("exit 3"), "{err}");

        fs::write(&check, "#!/usr/bin/env bash\nexit 0\n").unwrap();
        assert!(run_project_verification_gate(dir.to_str().unwrap(), &[]).is_none());

        // Non-code-only edits (e.g. README.md) must skip `.spavn/checks/*` even if failing.
        fs::write(&check, "#!/bin/sh\necho 'should-not-run'\nexit 1\n").unwrap();
        assert!(
            run_project_verification_gate(dir.to_str().unwrap(), &["README.md".to_string()])
                .is_none()
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
