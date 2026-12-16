//! Completion-claim verification for removal tasks.
//!
//! The model may see a tool output that lists several matching artifacts (for example three
//! `Hermes.app` bundles from `mdfind`), act on only the first one, and still say
//! "removed". This gate checks the model's own final claim against the paths its earlier
//! tool output in the same turn listed: if a claimed artifact still exists on disk, the
//! turn is sent back with the survivor list instead of accepting the false completion.

use std::path::Path;

const REMOVAL_CLAIMS: &[&str] = &[
    "kaldırıldı",
    "kaldırdım",
    "silindi",
    "sildim",
    "temizlendi",
    "temizledim",
    "removed",
    "deleted",
    "cleaned up",
    "uninstalled",
];

/// True when the text asserts that an artifact was removed.
pub fn claims_removal(text: &str) -> bool {
    let lower = text.to_lowercase();
    REMOVAL_CLAIMS.iter().any(|term| lower.contains(term))
}

/// Extracts absolute or `~/`-prefixed `.app` bundle paths from free-form tool output.
/// Lines such as `mdfind -name` results are the primary input; paths with spaces
/// (`/Applications/Hermes Agent.app`) are kept intact by scanning from the line's path start
/// through the first `.app` suffix.
pub fn extend_app_paths_from_text(text: &str, out: &mut Vec<String>) {
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        for marker in ["~/", "/"] {
            let mut search_start = 0usize;
            while let Some(rel_idx) = line[search_start..].find(marker) {
                let start = search_start + rel_idx;
                let prefix_ok = start == 0
                    || line[..start]
                        .chars()
                        .last()
                        .map(|c| {
                            c.is_whitespace() || matches!(c, '"' | '\'' | '(' | '[' | ':' | '=')
                        })
                        .unwrap_or(true);
                if prefix_ok {
                    let rest = &line[start..];
                    if let Some(lower_idx) = rest.to_ascii_lowercase().find(".app") {
                        let end = lower_idx + 4;
                        let candidate = &rest[..end];
                        if candidate.len() > 4 && !candidate.contains('\0') {
                            let ok = candidate == candidate.trim() && !candidate.ends_with('/');
                            if ok && !out.iter().any(|p| p == candidate) {
                                out.push(candidate.to_string());
                            }
                        }
                    }
                }
                search_start = start + marker.len();
                if search_start >= line.len() {
                    break;
                }
            }
        }
    }
}

fn artifact_basename(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
}

/// Returns candidates whose basename the claim mentions and for which `exists` is true.
/// A final answer that only mentions `/Applications/Hermes.app` must not count as proof
/// for the Debug/DerivedData copies of `Hermes.app`; all matching candidates are rejected
/// while any one survives.
pub fn surviving_claimed_artifacts<E>(
    final_text: &str,
    candidates: &[String],
    exists: E,
) -> Vec<String>
where
    E: Fn(&str) -> bool,
{
    if !claims_removal(final_text) {
        return Vec::new();
    }
    let lower = final_text.to_lowercase();
    let mut survivors = Vec::new();
    for candidate in candidates {
        let base = artifact_basename(candidate).to_lowercase();
        if base.len() < 5 || !lower.contains(&base) {
            continue;
        }
        if exists(candidate) && !survivors.iter().any(|p| p == candidate) {
            survivors.push(candidate.clone());
        }
    }
    survivors
}

pub fn removal_gate_message(survivors: &[String]) -> String {
    let mut msg = String::from(
        "[SPAVN REMOVAL VERIFICATION GATE]: You told the user the item was removed, but \
         earlier tool output in this same turn listed matching paths that still exist on disk:\n",
    );
    for path in survivors {
        msg.push_str("- ");
        msg.push_str(path);
        msg.push('\n');
    }
    msg.push_str(
        "Do not claim removal yet. Remove or verify every listed copy (find/mdfind/pgrep/strict \
         existence check) and then report the final verified state. Do not weaken or ignore \
         earlier evidence.",
    );
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_all_app_paths_including_spaces() {
        let output = "/Applications/Hermes.app\n/Applications/Hermes Agent.app\n\
            /Users/x/apps/hermes-mac/build/DerivedData/Build/Products/Debug/Hermes.app\n\
            /Users/x/Library/Developer/Xcode/DerivedData/Hermes-abc/Build/Products/Debug-iphoneos/Hermes.app\n";
        let mut paths = Vec::new();
        extend_app_paths_from_text(output, &mut paths);
        assert!(paths.iter().any(|p| p == "/Applications/Hermes.app"));
        assert!(paths.iter().any(|p| p == "/Applications/Hermes Agent.app"));
        assert_eq!(
            paths.iter().filter(|p| p.ends_with("/Hermes.app")).count(),
            3
        );
    }

    #[test]
    fn removal_claim_with_surviving_copy_is_flagged() {
        let candidates = vec![
            "/Applications/Hermes.app".to_string(),
            "/Users/x/apps/hermes-mac/build/Products/Debug/Hermes.app".to_string(),
            "/Applications/Hermes Agent.app".to_string(),
        ];
        let final_text = "/Applications/Hermes.app kaldırıldı, Efendim";
        let survivors = surviving_claimed_artifacts(final_text, &candidates, |p| {
            p != "/Applications/Hermes.app"
        });
        assert_eq!(
            survivors,
            vec!["/Users/x/apps/hermes-mac/build/Products/Debug/Hermes.app".to_string()]
        );
    }

    #[test]
    fn no_claim_or_no_survivor_is_clean() {
        let candidates = vec!["/Applications/Hermes.app".to_string()];
        assert!(surviving_claimed_artifacts("hâlâ açılıyor", &candidates, |_| true).is_empty());
        assert!(
            surviving_claimed_artifacts("Hermes.app kaldırıldı", &candidates, |_| false).is_empty()
        );
    }
}
