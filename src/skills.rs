use crate::config::{home_dir, spavn_dir};
use std::fs;
use std::path::PathBuf;

const CYAN: &str = "\x1b[36m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const MAGENTA: &str = "\x1b[35m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

#[derive(Debug, Clone)]
pub struct SkillEntry {
    pub name: String,
    pub source: &'static str,
    pub path: PathBuf,
    pub summary: String,
}

pub fn spavn_skills_dir() -> PathBuf {
    let dir = spavn_dir().join("skills");
    let _ = fs::create_dir_all(&dir);
    dir
}

fn first_summary_line(content: &str) -> String {
    for line in content.lines() {
        let t = line.trim();
        if t.is_empty() || t == "---" || t.starts_with("name:") {
            continue;
        }
        let clean = t
            .trim_start_matches('#')
            .trim_start_matches("description:")
            .trim()
            .trim_matches('"')
            .trim_matches('\'');
        if !clean.is_empty() {
            return clean.chars().take(62).collect();
        }
    }
    "Custom skill".to_string()
}

pub fn discover_skills() -> Vec<SkillEntry> {
    let mut list = Vec::new();
    let primary_dir = spavn_skills_dir();

    if let Ok(entries) = fs::read_dir(&primary_dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) == Some("md") {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    let content = fs::read_to_string(&p).unwrap_or_default();
                    list.push(SkillEntry {
                        name: stem.to_string(),
                        source: "spavn",
                        path: p,
                        summary: first_summary_line(&content),
                    });
                }
            }
        }
    }

    let shared_skills = home_dir().join(".claude").join("skills");
    if let Ok(entries) = fs::read_dir(&shared_skills) {
        for e in entries.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with('.') || name.starts_with("gsd-") {
                continue;
            }
            let skill_md = p.join("SKILL.md");
            if skill_md.exists() {
                let content = fs::read_to_string(&skill_md).unwrap_or_default();
                list.push(SkillEntry {
                    name: name.to_string(),
                    source: "shared",
                    path: skill_md,
                    summary: first_summary_line(&content),
                });
            }
        }
    }

    list.sort_by(|a, b| {
        let rank = |s: &str| if s == "spavn" { 0u8 } else { 1u8 };
        rank(&a.source)
            .cmp(&rank(&b.source))
            .then_with(|| a.name.cmp(&b.name))
    });
    list
}

pub fn save_custom_skill(name: &str, instructions: &str) -> Result<PathBuf, String> {
    let clean_name: String = name
        .trim()
        .trim_start_matches('@')
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if clean_name.is_empty() {
        return Err("Invalid skill name.".to_string());
    }
    let path = spavn_skills_dir().join(format!("{}.md", clean_name));
    let body = format!("# Skill: {}\n{}\n", clean_name, instructions.trim());
    fs::write(&path, body).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Writes a managed skill with OMP-style YAML frontmatter (`name`, `description`) and a
/// Markdown body. Existing custom skills saved by `/skill` stay compatible: this only changes
/// the file header, and `load_skill_content` returns the whole file.
pub fn save_skill_with_description(
    name: &str,
    description: &str,
    body: &str,
) -> Result<PathBuf, String> {
    let clean_name: String = name
        .trim()
        .trim_start_matches('@')
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if clean_name.is_empty() {
        return Err("Invalid skill name.".to_string());
    }
    let desc = description.replace(['\r', '\n'], " ");
    let desc = desc.split_whitespace().collect::<Vec<_>>().join(" ");
    if desc.is_empty() {
        return Err("Skill description cannot be empty.".to_string());
    }
    let body = body.trim();
    if body.is_empty() {
        return Err("Skill body cannot be empty.".to_string());
    }
    let path = spavn_skills_dir().join(format!("{}.md", clean_name));
    let content = format!(
        "---\nname: {}\ndescription: {}\n---\n\n{}\n",
        clean_name, desc, body
    );
    fs::write(&path, content).map_err(|e| e.to_string())?;
    Ok(path)
}

pub fn remove_custom_skill(name: &str) -> Result<(), String> {
    let raw = name.trim().trim_start_matches('@');
    if raw.is_empty()
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains("..")
        || !raw
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("Invalid skill name: '{}'.", raw));
    }
    let path = spavn_skills_dir().join(format!("{}.md", raw));
    if !path.exists() {
        return Err(format!("~/.spavn/skills/{}.md not found.", raw));
    }
    fs::remove_file(&path).map_err(|e| e.to_string())
}

pub fn load_skill_content(name: &str) -> Option<(SkillEntry, String)> {
    let clean = name.trim().trim_start_matches('@').to_lowercase();
    let skills = discover_skills();
    for s in skills {
        if s.name.to_lowercase() == clean {
            if let Ok(content) = fs::read_to_string(&s.path) {
                return Some((s, content));
            }
        }
    }
    None
}

/// Extracts the `@name` skill tokens appearing anywhere in `user_input`.
///
/// A token is only accepted when the `@` starts a word and is followed by at least one
/// alphanumeric/`-`/`_` character; trailing punctuation (`@vitest,`) is dropped.
pub fn inline_skill_tokens(user_input: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for token in user_input.split_whitespace() {
        let trimmed =
            token.trim_start_matches(|c: char| matches!(c, '(' | '[' | '{' | '"' | '\'' | '`'));
        let Some(tag) = trimmed.strip_prefix('@') else {
            continue;
        };
        let clean: String = tag
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if !clean.is_empty() {
            names.push(clean);
        }
    }
    names
}

pub fn expand_inline_skills(user_input: &str) -> (String, Vec<String>) {
    let mut candidate_names: Vec<String> = inline_skill_tokens(user_input);

    let lower = user_input.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .filter(|w| w.len() >= 3)
        .collect();
    let all_skills = discover_skills();
    for s in &all_skills {
        if s.source == "spavn" && words.contains(&s.name.to_lowercase().as_str()) {
            candidate_names.push(s.name.clone());
        }
    }

    let mut activated = Vec::new();
    let mut extra_blocks = String::new();

    for name in candidate_names {
        let clean = name.trim().trim_start_matches('@').to_lowercase();
        let Some(entry) = all_skills.iter().find(|s| s.name.to_lowercase() == clean) else {
            continue;
        };
        if activated.contains(&entry.name) {
            continue;
        }
        if let Ok(content) = fs::read_to_string(&entry.path) {
            activated.push(entry.name.clone());
            let capped = if content.chars().count() > 2_000 {
                let head: String = content.chars().take(2_000).collect();
                format!("{}\n… [skill truncated at 2000 chars]", head)
            } else {
                content
            };
            extra_blocks.push_str(&format!(
                "\n\n<active_skill name=\"{}\" path=\"{}\">\n{}\n</active_skill>",
                entry.name,
                entry.path.display(),
                capped.trim()
            ));
        }
    }

    if extra_blocks.is_empty() {
        (user_input.to_string(), activated)
    } else {
        (format!("{}{}", user_input, extra_blocks), activated)
    }
}

pub fn render_skills_panel() {
    let skills = discover_skills();
    println!(
        "\n{}╭─ 🧩 SPAVN SKILLS CENTER (mention @skill in a message to activate) ────{}",
        CYAN, RESET
    );
    for s in &skills {
        let badge = if s.source == "spavn" {
            format!("{}[SPAVN]{}", GREEN, RESET)
        } else {
            format!("{}[ORTAK]{}", MAGENTA, RESET)
        };
        println!(
            "{}│{}  {} {:<26} {}│{} {}{}{}",
            CYAN,
            RESET,
            badge,
            format!("@{}", s.name),
            CYAN,
            RESET,
            DIM,
            s.summary,
            RESET
        );
    }
    println!(
        "{}├─ ⚡ Komutlar ──────────────────────────────────────────────────────────────{}",
        CYAN, RESET
    );
    println!(
        "{}│{}  {}/skill add <ad> <kural>{}  Yeni yetenek ekle (~/.spavn/skills/<ad>.md)",
        CYAN, RESET, YELLOW, RESET
    );
    println!(
        "{}│{}  {}/skill show <name>{}         View skill content · {}/skill rm <name>{} Delete",
        CYAN, RESET, YELLOW, RESET, YELLOW, RESET
    );
    println!(
        "{}│{}  {}@<name> <your message>{}        Inject only that skill into this message",
        CYAN, RESET, GREEN, RESET
    );
    println!(
        "{}╰────────────────────────────────────────────────────────────────────────────{}",
        CYAN, RESET
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_summary_line_skips_frontmatter_and_heading_marks() {
        let doc = "---\nname: vitest\ndescription: \"Run unit tests\"\n---\n\n# Heading\nBody";
        assert_eq!(first_summary_line(doc), "Run unit tests");

        let heading_only = "---\nname: x\n---\n\n## Avro schema notes\n";
        assert_eq!(first_summary_line(heading_only), "Avro schema notes");

        assert_eq!(first_summary_line(""), "Custom skill");
        assert_eq!(first_summary_line("---\nname: y\n---\n"), "Custom skill");
    }

    #[test]
    fn first_summary_line_caps_at_62_chars() {
        let long = "a".repeat(200);
        assert_eq!(first_summary_line(&long).chars().count(), 62);
    }

    #[test]
    fn inline_tokens_take_leading_alnum_dash_and_underscore_only() {
        assert_eq!(
            inline_skill_tokens("@vitest ile @rust-review-2 çalıştır"),
            vec!["vitest".to_string(), "rust-review-2".to_string()]
        );
        // Trailing punctuation is trimmed, the token itself still activates.
        assert_eq!(
            inline_skill_tokens("@vitest, koş"),
            vec!["vitest".to_string()]
        );
        // A bare `@` or an `@` glued to a non-word char yields nothing.
        assert!(inline_skill_tokens("@ @! sağlık").is_empty());
        // Mid-word `@` (inside an email) never activates a skill.
        assert!(inline_skill_tokens("mail me: a@b.com").is_empty());
        // Underscores are preserved.
        assert_eq!(
            inline_skill_tokens("@gog_validate"),
            vec!["gog_validate".to_string()]
        );
        // Wrapped tokens in parens, quotes, or backticks still activate.
        assert_eq!(
            inline_skill_tokens("(@vitest) \"@rust\" `@telya`"),
            vec![
                "vitest".to_string(),
                "rust".to_string(),
                "telya".to_string()
            ]
        );
    }

    #[test]
    fn remove_custom_skill_rejects_path_traversal() {
        assert!(remove_custom_skill("../../etc/passwd").is_err());
        assert!(remove_custom_skill("a/b").is_err());
        assert!(remove_custom_skill("..").is_err());
        assert!(remove_custom_skill("").is_err());
    }
}
