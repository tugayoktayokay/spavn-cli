//! Write containment for relative paths.
//!
//! A path that *looks* inside the workspace can still resolve outside it through a symlink or
//! `..`. Tool arguments are model-controlled, so `edit`/`write` must compare the resolved target
//! against the resolved workspace before touching disk. Absolute and `~`-rooted paths stay
//! allowed: those are explicit user requests, not an escape hidden behind a relative path.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::config::expand_user_path;

/// Expands `~`, then resolves a relative path against `cwd`.
fn absolute(cwd: &Path, raw: &str) -> PathBuf {
    let expanded = expand_user_path(raw);
    if expanded.is_absolute() || expanded.has_root() {
        expanded
    } else {
        cwd.join(expanded)
    }
}

/// Lexically removes `.` and `..` without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolves symlinks as far as the path exists, then appends the still-missing suffix.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    // A broken symlink still names a destination; following it is exactly the escape we care
    // about. `canonicalize` fails for it, so read the link explicitly.
    if let Ok(dest) = fs::read_link(path) {
        let dest = if dest.is_absolute() || dest.has_root() {
            dest
        } else {
            path.parent().unwrap_or(Path::new(".")).join(dest)
        };
        return resolve(&normalize(&dest));
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = path;
    while !cursor.exists() {
        let Some(name) = cursor.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
    }
    let mut base = fs::canonicalize(cursor).unwrap_or_else(|_| cursor.to_path_buf());
    for part in missing.iter().rev() {
        base.push(part);
    }
    base
}

/// Rejects a relative write target that resolves outside `cwd`.
///
/// Returns `Ok(())` for paths inside the workspace, for absolute paths, and for `~` paths.
/// A rejection names the resolved target so the model can correct itself instead of retrying
/// the same symlink.
pub fn guard_write_target(cwd: &Path, raw: &str) -> Result<(), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(());
    }
    let explicit =
        Path::new(raw).is_absolute() || Path::new(raw).has_root() || raw.starts_with('~');
    if explicit {
        return Ok(());
    }
    let root = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let requested = normalize(&absolute(cwd, raw));
    let resolved = resolve(&requested);
    if resolved.starts_with(&root) {
        return Ok(());
    }
    Err(format!(
        "SPAVN PATH GUARD: refusing to write {raw:?} — it resolves to {}, outside the workspace {}. \
         A symlink or `..` must not redirect a relative path outside the project. \
         Use a path inside the workspace, or ask the user before writing outside it.",
        resolved.display(),
        root.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("spavn-path-guard-{name}-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn normal_relative_write_is_allowed() {
        let root = scratch("normal");
        assert!(guard_write_target(&root, "src/new.rs").is_ok());
    }

    #[test]
    fn dotdot_escape_is_rejected() {
        let root = scratch("dotdot");
        let err = guard_write_target(&root, "../outside.txt").unwrap_err();
        assert!(err.contains("outside the workspace"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_rejected() {
        let root = scratch("symlink");
        let outside = scratch("outside");
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let err = guard_write_target(&root, "link/pwned.txt").unwrap_err();
        assert!(err.contains("outside the workspace"), "{err}");
        assert!(!outside.join("pwned.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_inside_workspace_is_allowed() {
        let root = scratch("inside");
        fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        assert!(guard_write_target(&root, "link/ok.txt").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn broken_symlink_escape_is_rejected() {
        let root = scratch("broken");
        let outside = scratch("broken-outside");
        std::os::unix::fs::symlink(outside.join("missing.txt"), root.join("link")).unwrap();
        let err = guard_write_target(&root, "link").unwrap_err();
        assert!(err.contains("outside the workspace"), "{err}");
    }

    #[test]
    fn explicit_absolute_path_is_allowed() {
        let root = scratch("absolute");
        let outside = scratch("absolute-outside");
        let target = outside.join("config.yaml");
        assert!(guard_write_target(&root, target.to_str().unwrap()).is_ok());
    }
}

/// Best-effort shell guard: rejects write/delete commands whose *relative* path operands or
/// redirection targets resolve outside `cwd` through a symlink or `..`.
///
/// Absolute and `~` targets remain allowed, matching [`guard_write_target`]. This is not a
/// sandbox: arbitrary interpreters can still compute a path. It closes the common
/// `rm -rf link`, `cp file link`, `echo > link/file`, `find link -delete` escape that a
/// model can reach without an explicit absolute path.
pub fn guard_shell_command(cwd: &Path, command: &str) -> Result<(), String> {
    let tokens = shell_tokens(command);
    guard_tokens(cwd, &tokens, 0)
}

fn guard_tokens(cwd: &Path, tokens: &[String], depth: usize) -> Result<(), String> {
    if depth > 2 {
        return Ok(());
    }
    // Redirections are independent of the command word.
    for i in 0..tokens.len() {
        let t = tokens[i].as_str();
        let is_redirect = matches!(t, ">" | ">>" | "1>" | "2>" | "&>" | "1>>" | "2>>");
        if !is_redirect {
            continue;
        }
        if let Some(target) = tokens.get(i + 1) {
            if target.starts_with('&') || target == "-" {
                continue;
            }
            check_candidate(cwd, target)?;
        }
    }

    for segment in tokens.split(|t| matches!(t.as_str(), ";" | "&&" | "||" | "|" | "(" | ")")) {
        if segment.is_empty() {
            continue;
        }
        let mut idx = 0;
        while idx < segment.len() && is_prefix_word(&segment[idx]) {
            idx += 1;
        }
        if idx >= segment.len() {
            continue;
        }
        let command_word = basename(&segment[idx]);
        let rest = &segment[idx + 1..];

        if matches!(command_word, "bash" | "sh" | "zsh" | "dash") {
            if let Some(pos) = rest.iter().position(|t| t == "-c") {
                if let Some(script) = rest.get(pos + 1) {
                    guard_tokens(cwd, &shell_tokens(script), depth + 1)?;
                }
            }
            continue;
        }

        let write_cmd = matches!(
            command_word,
            "rm" | "rmdir"
                | "mv"
                | "cp"
                | "touch"
                | "mkdir"
                | "tee"
                | "truncate"
                | "install"
                | "dd"
                | "sed"
                | "perl"
                | "find"
                | "tar"
                | "unzip"
        );
        if !write_cmd {
            continue;
        }
        // `sed`/`perl` only write with an in-place flag.
        if matches!(command_word, "sed" | "perl") && !rest.iter().any(|t| t.starts_with("-i")) {
            continue;
        }
        if command_word == "find"
            && !rest
                .iter()
                .any(|t| t == "-delete" || t == "-exec" || t == "-execdir")
        {
            continue;
        }

        let mut i = 0;
        while i < rest.len() {
            let t = rest[i].as_str();
            if t == "--" {
                i += 1;
                continue;
            }
            let candidate = if command_word == "dd" {
                t.strip_prefix("of=")
            } else if (matches!(command_word, "tar") && (t == "-C" || t == "--directory"))
                || (command_word == "unzip" && t == "-d")
            {
                i += 1;
                rest.get(i).map(String::as_str)
            } else if t.starts_with('-') {
                None
            } else {
                Some(t)
            };
            if let Some(c) = candidate {
                check_candidate(cwd, c)?;
            }
            i += 1;
        }
    }
    Ok(())
}

fn check_candidate(cwd: &Path, candidate: &str) -> Result<(), String> {
    let candidate = candidate.trim_matches(|c| c == '"' || c == '\'');
    if candidate.is_empty()
        || candidate == "-"
        || candidate.starts_with('$')
        || candidate.contains("://")
        || candidate.starts_with("/dev/")
        || candidate.starts_with("&")
    {
        return Ok(());
    }
    guard_write_target(cwd, candidate)
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn is_prefix_word(word: &str) -> bool {
    matches!(word, "sudo" | "command" | "exec" | "env" | "nohup" | "time")
        || (word.contains('=') && !word.contains('/') && !word.starts_with('-'))
}

/// Splits a shell command into words and control operators, honouring single/double quotes.
fn shell_tokens(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = command.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            ';' | '|' | '&' | '(' | ')' | '>' | '<' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                if (ch == '>' || ch == '<') && chars.peek() == Some(&ch) {
                    chars.next();
                    out.push(format!("{ch}{ch}"));
                } else {
                    out.push(ch.to_string());
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod shell_tests {
    use super::*;

    #[cfg(unix)]
    fn root_with_link() -> (PathBuf, PathBuf) {
        // A counter, not the clock alone: macOS time ticks in microseconds and tests run in parallel.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = format!(
            "{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let root = std::env::temp_dir().join(format!("spavn-shell-guard-{unique}"));
        let outside = std::env::temp_dir().join(format!("spavn-shell-guard-out-{unique}"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        (root, outside)
    }

    #[cfg(unix)]
    #[test]
    fn redirection_through_symlink_is_rejected() {
        let (root, _) = root_with_link();
        assert!(guard_shell_command(&root, "echo hi > link/pwned.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rm_through_symlink_is_rejected() {
        let (root, _) = root_with_link();
        assert!(guard_shell_command(&root, "rm -rf link").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cp_into_symlink_is_rejected() {
        let (root, _) = root_with_link();
        assert!(guard_shell_command(&root, "cp a.txt link/a.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn nested_bash_script_is_checked() {
        let (root, _) = root_with_link();
        assert!(guard_shell_command(&root, "bash -c 'echo hi > link/pwned.txt'").is_err());
    }

    #[test]
    fn dotdot_redirection_is_rejected() {
        let root = std::env::temp_dir().join(format!("spavn-shell-dotdot-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        assert!(guard_shell_command(&root, "echo hi > ../outside.txt").is_err());
    }

    #[test]
    fn absolute_redirection_is_allowed() {
        let root = std::env::temp_dir().join(format!("spavn-shell-abs-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        assert!(guard_shell_command(&root, "echo hi > /tmp/spavn-ok.txt").is_ok());
    }

    #[test]
    fn ordinary_read_is_allowed() {
        let root = std::env::temp_dir().join(format!("spavn-shell-read-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        assert!(guard_shell_command(&root, "cat README.md").is_ok());
        assert!(guard_shell_command(&root, "grep -n foo src/main.rs").is_ok());
    }

    #[cfg(unix)]
    use std::time::{SystemTime, UNIX_EPOCH};
}
