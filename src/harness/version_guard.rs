//! Deterministic version-bump guard.
//!
//! Project policy (e.g. CarHub `version-bump` rule) allows version bumps only in a
//! `release:` commit. The rule engine can remind at edit time, but the final tree is the
//! source of truth: this module detects whether a version-bearing field changed in a turn.

fn is_version_file(path: &str) -> bool {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "build.gradle"
            | "build.gradle.kts"
            | "gradle.properties"
            | "cargo.toml"
            | "package.json"
            | "pubspec.yaml"
            | "info.plist"
            | "androidmanifest.xml"
            | "pyproject.toml"
    )
}

fn is_version_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') || t.starts_with("//") {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    lower.contains("versionname")
        || lower.contains("versioncode")
        || lower.starts_with("version")
        || lower.starts_with("\"version\"")
}

fn diff_version_lines(before: &str, after: &str) -> (Vec<String>, Vec<String>) {
    fn counts(text: &str) -> std::collections::HashMap<&str, usize> {
        let mut map = std::collections::HashMap::new();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            *map.entry(line).or_insert(0) += 1;
        }
        map
    }
    fn surplus<'a>(
        text: &'a str,
        mut other: std::collections::HashMap<&str, usize>,
    ) -> Vec<&'a str> {
        let mut out = Vec::new();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            match other.get_mut(line) {
                Some(n) if *n > 0 => *n -= 1,
                _ => out.push(line),
            }
        }
        out
    }
    (
        surplus(after, counts(before))
            .into_iter()
            .filter(|l| is_version_line(l))
            .map(str::to_string)
            .collect(),
        surplus(before, counts(after))
            .into_iter()
            .filter(|l| is_version_line(l))
            .map(str::to_string)
            .collect(),
    )
}

/// Returns a human-readable detail when `path` is a version manifest and version fields
/// changed between `before` and `after`.
pub fn version_bump_detail(path: &str, before: &str, after: &str) -> Option<String> {
    if !is_version_file(path) {
        return None;
    }
    let (added, removed) = diff_version_lines(before, after);
    if added.is_empty() && removed.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for r in removed.iter().take(3) {
        parts.push(format!("removed `{}`", clip(r)));
    }
    for a in added.iter().take(3) {
        parts.push(format!("added `{}`", clip(a)));
    }
    Some(format!("{path}: {}", parts.join(", ")))
}

fn clip(line: &str) -> String {
    let t = line.trim();
    if t.chars().count() <= 80 {
        t.to_string()
    } else {
        let mut s: String = t.chars().take(77).collect();
        s.push_str("...");
        s
    }
}

/// Latest commit subject helper used by the turn gate to see whether the model resolved the
/// bump with a `release:` commit.
pub fn head_subject_is_release(cwd: &std::path::Path) -> bool {
    std::process::Command::new("git")
        .args(["-C", &cwd.to_string_lossy(), "log", "-1", "--pretty=%s"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_ascii_lowercase().starts_with("release:"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_android_version_bump() {
        let before = "android {\n  versionCode = 23\n  versionName = \"1.2.23\"\n}\n";
        let after = "android {\n  versionCode = 24\n  versionName = \"1.2.24\"\n}\n";
        let d = version_bump_detail("app/build.gradle.kts", before, after).unwrap();
        assert!(d.contains("versionCode"), "{d}");
        assert!(d.contains("versionName"), "{d}");
    }

    #[test]
    fn ignores_unrelated_manifest_edits_and_other_files() {
        let before = "android {\n  versionName = \"1.2.23\"\n  compileSdk = 34\n}\n";
        let after = "android {\n  versionName = \"1.2.23\"\n  compileSdk = 35\n}\n";
        assert!(version_bump_detail("app/build.gradle.kts", before, after).is_none());
        assert!(version_bump_detail("src/version.rs", "version = 1", "version = 2").is_none());
    }
}
