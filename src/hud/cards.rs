use super::*;

/// Caches the git branch per working directory so state-change renders
/// (/model, /clear, /reload) don't re-spawn `git rev-parse` when cwd is unchanged.
static GIT_BRANCH_CACHE: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);

fn cached_git_branch(cwd: &str) -> Option<String> {
    if let Ok(hit) = GIT_BRANCH_CACHE.lock() {
        if let Some((ref c, ref b)) = *hit {
            if c == cwd {
                return Some(b.clone());
            }
        }
    }
    let branch = Command::new("git")
        .args(["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|b| !b.is_empty());
    if let Ok(mut guard) = GIT_BRANCH_CACHE.lock() {
        *guard = Some((cwd.to_string(), branch.clone().unwrap_or_default()));
    }
    branch
}

pub fn strip_internal_tags_for_display(raw: &str) -> String {
    let mut s = raw.trim();
    loop {
        if let Some(start) = s.find("<spavn_knowledge_artifacts>") {
            if let Some(end) = s[start..].find("</spavn_knowledge_artifacts>") {
                s = s[start + end + "</spavn_knowledge_artifacts>".len()..].trim();
                continue;
            }
        }
        if let Some(start) = s.find("<active_skill") {
            if let Some(end) = s[start..].find("</active_skill>") {
                s = s[start + end + "</active_skill>".len()..].trim();
                continue;
            }
        }
        if s.starts_with("[SPAVN ROLE:")
            || s.starts_with("[ROLE:")
            || s.starts_with("[SPAVN PHASE:")
        {
            if let Some(nl) = s.find("\n\n") {
                s = s[nl + 2..].trim();
                continue;
            } else if let Some(nl) = s.find('\n') {
                s = s[nl + 1..].trim();
                continue;
            }
        }
        break;
    }
    s.to_string()
}

pub enum PromptEvent {
    Submit(String),
    CycleAccess,
    CyclePhase,
    Reload,
    ShowSkills,
    Exit,
}

static BG_QUOTA_LINE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn quota_quick_cache_path() -> std::path::PathBuf {
    crate::config::spavn_dir().join("quota_quick_cache.txt")
}

pub fn fetch_quick_quota_line() -> String {
    let cfg = load_user_config();
    if let Some(ref script_raw) = cfg.quota_quick_script {
        let script_path = expand_user_path(script_raw);
        if script_path.exists() {
            let node_bin = if Path::new("/opt/homebrew/bin/node").exists() {
                "/opt/homebrew/bin/node"
            } else {
                "node"
            };
            if let Ok(mut child) = Command::new(node_bin)
                .arg(script_path.to_string_lossy().to_string())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => {
                            if let Ok(out) = child.wait_with_output() {
                                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                                if !s.is_empty() {
                                    let _ =
                                        crate::config::write_atomic(&quota_quick_cache_path(), &s);
                                    return s;
                                }
                            }
                            break;
                        }
                        Ok(None) => {
                            if std::time::Instant::now() >= deadline {
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(15));
                        }
                        Err(_) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                    }
                }
            }
        }
    }
    tr_en("BYOK & Yerel Hazır (/byok)", "BYOK & Local Ready (/byok)").to_string()
}

/// Non-blocking startup quota reader: returns the last cached quota line in <1ms
/// and refreshes `quota_quick_script` on a background thread (with a 2s hard timeout).
pub fn fetch_quick_quota_line_nonblocking() -> String {
    let cfg = load_user_config();
    let has_script = cfg
        .quota_quick_script
        .as_deref()
        .map(|s| expand_user_path(s).exists())
        .unwrap_or(false);
    if !has_script {
        return tr_en("BYOK & Yerel Hazır (/byok)", "BYOK & Local Ready (/byok)").to_string();
    }
    let cached = std::fs::read_to_string(quota_quick_cache_path())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            tr_en("BYOK & Yerel Hazır (/byok)", "BYOK & Local Ready (/byok)").to_string()
        });
    let _ = std::thread::Builder::new()
        .name("spavn-quota-quick".to_string())
        .spawn(|| {
            let fresh = fetch_quick_quota_line();
            if let Ok(mut slot) = BG_QUOTA_LINE.lock() {
                *slot = Some(fresh);
            }
        });
    cached
}

/// Takes a freshly computed background quota line if ready.
pub fn take_updated_quota_line() -> Option<String> {
    BG_QUOTA_LINE.lock().ok().and_then(|mut s| s.take())
}

pub fn render_welcome_header(
    _endpoint: &ModelEndpoint,
    _access: AccessMode,
    _default_host: &str,
    cwd: &str,
    session_name: &str,
) {
    let home = std::env::var("HOME").unwrap_or_default();
    let short_cwd = if !home.is_empty() && cwd.starts_with(&home) {
        let rest = &cwd[home.len()..];
        if rest.is_empty() {
            "~".to_string()
        } else {
            format!("~{}", rest)
        }
    } else {
        cwd.to_string()
    };
    let short_session = session_name
        .trim_end_matches(".jsonl")
        .trim_start_matches("session-");
    let git_branch = cached_git_branch(cwd);

    // TrueColor 24-bit gradient from spavn-symbol.svg (#B45CFF -> #7968FF -> #6EDFFF, center star #78EDFF)
    let logo_r1 = concat!(
        "\x1b[38;2;180;92;255m▛",
        "\x1b[38;2;166;96;255m▀",
        "\x1b[38;2;148;100;255m▚",
        " ",
        "\x1b[38;2;128;118;255m▞",
        "\x1b[38;2;118;150;255m▀",
        "\x1b[38;2;110;185;255m▜\x1b[0m",
    );
    let logo_r2 = concat!(
        "\x1b[38;2;166;96;255m▀",
        " ",
        "\x1b[38;2;135;140;255m▚",
        "\x1b[1;38;2;120;237;255m✦\x1b[22m",
        "\x1b[38;2;118;195;255m▞",
        " ",
        "\x1b[38;2;108;150;255m▀\x1b[0m",
    );
    let logo_r3 = concat!(
        "\x1b[38;2;148;98;255m▙",
        "\x1b[38;2;135;102;255m▄",
        "\x1b[38;2;125;120;255m▞",
        " ",
        "\x1b[38;2;114;165;255m▚",
        "\x1b[38;2;108;130;255m▄",
        "\x1b[38;2;103;95;255m▟\x1b[0m",
    );

    let sep = format!(" {}·{} ", DIM, RESET);
    let row1_info = format!(
        "{}\x1b[38;2;180;92;255mS\x1b[38;2;156;98;255mP\x1b[38;2;132;112;255mA\x1b[38;2;118;162;255mV\x1b[38;2;120;237;255mN{} {}\x1b[38;2;166;96;255mv{}{}{}Autonomous Engineering Harness{}",
        BOLD,
        RESET,
        BOLD,
        env!("CARGO_PKG_VERSION"),
        RESET,
        sep,
        RESET
    );
    let row2_info = if let Some(br) = git_branch {
        format!(
            "📂 {}{}{}{}🌿 {}{}{}",
            CYAN, short_cwd, RESET, sep, GREEN, br, RESET
        )
    } else {
        format!("📂 {}{}{}", CYAN, short_cwd, RESET)
    };
    let row3_info = format!("💬 {}{}{}", DIM, short_session, RESET);

    let term_prog = std::env::var("TERM_PROGRAM").unwrap_or_default();
    let lc_term = std::env::var("LC_TERMINAL").unwrap_or_default();
    let supports_osc1337 =
        term_prog == "iTerm.app" || term_prog == "WezTerm" || lc_term == "iTerm2";

    let (_, cols) = term_size();
    println!();
    if supports_osc1337 {
        const LOGO_PNG_B64: &str = include_str!("logo_b64.txt");
        let info_w = cols.saturating_sub(11).max(20);
        let (r1, _) = truncate_ansi_to_width(&row1_info, info_w);
        let (r2, _) = truncate_ansi_to_width(&row2_info, info_w);
        let (r3, _) = truncate_ansi_to_width(&row3_info, info_w);
        print!(
            "  \x1b]1337;File=inline=1;size=3660;width=6;height=3;preserveAspectRatio=1:{}\x07\x1b[2A\x1b[10G{}\r\n\x1b[10G{}\r\n\x1b[10G{}\r\n",
            LOGO_PNG_B64.trim(),
            r1,
            r2,
            r3
        );
    } else {
        let max_w = cols.saturating_sub(1).max(20);
        for raw_line in [
            format!("  {}   {}", logo_r1, row1_info),
            format!("  {}   {}", logo_r2, row2_info),
            format!("  {}   {}", logo_r3, row3_info),
        ] {
            let (trunc, _) = truncate_ansi_to_width(&raw_line, max_w);
            println!("{}", trunc);
        }
    }
    let _ = io::stdout().flush();
}

pub fn redraw_full_viewport(
    endpoint: &ModelEndpoint,
    access: AccessMode,
    default_host: &str,
    cwd: &str,
    session_name: &str,
    messages: &[crate::router::ChatMessage],
) {
    print!("\x1b[?2026h\x1b[?25l\x1b[?7l\x1b[2J\x1b[3J\x1b[H\x1b[?7h");
    render_welcome_header(endpoint, access, default_host, cwd, session_name);
    let visible_msgs: Vec<&crate::router::ChatMessage> = messages
        .iter()
        .skip(1)
        .filter(|m| m.role == "user" || m.role == "assistant")
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();

    for m in visible_msgs {
        let Some(ref raw_content) = m.content else {
            continue;
        };
        if m.role == "user" {
            if raw_content.starts_with("[SPAVN VERIFICATION GATE]")
                || raw_content.starts_with("[SPAVN Auto-Compact")
                || raw_content.starts_with("[SPAVN Semantic Context Handoff")
                || raw_content.starts_with("[LIVE USER STEERING")
                || raw_content.starts_with("[SPAVN FOCUS GATE")
                || raw_content.starts_with("[Self-Correction")
            {
                continue;
            }
            let clean = strip_internal_tags_for_display(raw_content);
            if clean.is_empty() {
                continue;
            }
            println!(
                "\n{}╭─{} {}👤 {}{}",
                CYAN,
                RESET,
                BOLD,
                tr_en("Siz", "You"),
                RESET
            );
            for line in clean.lines() {
                println!("{}│{} {}{}{}", CYAN, RESET, BOLD, line, RESET);
            }
            println!("{}╰─{}", CYAN, RESET);
        } else if m.role == "assistant" {
            let clean = raw_content.trim();
            if clean.is_empty() {
                continue;
            }
            render_assistant_header(&endpoint.key);
            let mut md = MarkdownStreamRenderer::new();
            md.push_replay(clean);
            md.finish();
            println!("{}╰─{}", CYAN, RESET);
        }
    }
    let _ = io::stdout().flush();
}

/// Boxed upgrade notice for the welcome banner and the input loop.
///
/// Prints nothing unless a newer release was actually found, so the caller can render it
/// unconditionally. The wording carries the exact command for the channel this binary was
/// installed from, so the user never has to look it up.
pub fn render_update_notice(info: &crate::update::UpdateInfo) {
    let (_, cols) = term_size();
    let max_w = cols.saturating_sub(2).max(30);
    let title = tr_en("YENİ SÜRÜM VAR", "NEW VERSION AVAILABLE");
    let top_rule_w = max_w.saturating_sub(visible_width(title) + 8).min(52);
    let bot_rule_w = (info.url.chars().count().max(info.command.chars().count()) + 12)
        .min(max_w.saturating_sub(2))
        .min(72);
    println!(
        "\n{}╭─ ⬆️  {} {}{}",
        YELLOW,
        title,
        "─".repeat(top_rule_w),
        RESET
    );
    println!(
        "{}│{}  {}v{} → {}{}{}v{}{}",
        YELLOW, RESET, DIM, info.current, RESET, BOLD, GREEN, info.latest, RESET
    );
    println!(
        "{}│{}  {}: {}{}{}",
        YELLOW,
        RESET,
        tr_en("Güncelle", "Update"),
        BOLD,
        info.command,
        RESET
    );
    if !info.url.is_empty() {
        println!("{}│{}  {}{}{}", YELLOW, RESET, DIM, info.url, RESET);
    }
    println!("{}╰{}{}", YELLOW, "─".repeat(bot_rule_w), RESET);
}

pub(crate) fn bar_for_pct(pct: f64) -> String {
    let filled = ((pct / 10.0).round() as usize).min(10);
    let empty = 10 - filled;
    let color = if pct >= 50.0 {
        GREEN
    } else if pct >= 20.0 {
        YELLOW
    } else {
        RED
    };
    format!(
        "{}{}{}{}",
        color,
        "█".repeat(filled),
        "░".repeat(empty),
        RESET
    )
}

pub fn render_full_quota_card() {
    let cfg = load_user_config();
    let Some(ref script_raw) = cfg.quota_full_script else {
        println!(
            "\n{}ℹ️  External quota script is not defined (~/.spavn/config.json -> quota_full_script). For BYOK provider status, use the `/byok` command.{}",
            YELLOW, RESET
        );
        return;
    };
    let script_path = expand_user_path(script_raw);
    if !script_path.exists() {
        println!(
            "\n{}Quota script not found: {}{}",
            YELLOW,
            script_path.display(),
            RESET
        );
        return;
    }

    let mut spin = LiveSpinner::start("Querying multi-account rate limits");
    let node_bin = if Path::new("/opt/homebrew/bin/node").exists() {
        "/opt/homebrew/bin/node"
    } else {
        "node"
    };
    let out = Command::new(node_bin)
        .arg(script_path.to_string_lossy().to_string())
        .output();
    spin.stop();

    let Ok(o) = out else {
        println!("{}Could not fetch quota info.{}", RED, RESET);
        return;
    };
    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&o.stdout) else {
        println!("{}Rate limit response could not be parsed.{}", RED, RESET);
        return;
    };

    println!(
        "\n{}╭─ 🔋 SPAVN RATE LIMIT PANEL ─────────────────────────────────────────────────────{}",
        CYAN, RESET
    );
    if let Some(arr) = parsed.as_array() {
        for acc in arr {
            let email = acc.get("email").and_then(|v| v.as_str()).unwrap_or("?");
            let active = acc.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
            let badge = if active { "🟢 [ACTIVE]" } else { "⚪" };
            println!("{}│{} {} {}{}{}", CYAN, RESET, badge, BOLD, email, RESET);
            if let Some(groups) = acc.get("groups").and_then(|v| v.as_array()) {
                for g in groups {
                    let gname = g.get("displayName").and_then(|v| v.as_str()).unwrap_or("");
                    if let Some(buckets) = g.get("buckets").and_then(|v| v.as_array()) {
                        for b in buckets {
                            let bname = b.get("displayName").and_then(|v| v.as_str()).unwrap_or("");
                            let pct = b
                                .get("remainingPercent")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0);
                            println!(
                                "{}│{}    ├─ {:<18} {:<26} {} {:>5.1}%",
                                CYAN,
                                RESET,
                                gname,
                                bname,
                                bar_for_pct(pct),
                                pct
                            );
                        }
                    }
                }
            }
        }
    }
    println!(
        "{}╰────────────────────────────────────────────────────────────────────────────{}",
        CYAN, RESET
    );
}

pub fn render_fleet_radar() {
    let cfg = load_user_config();
    let mut spin = LiveSpinner::start("Scanning defined work targets (hosts)");

    let handles: Vec<_> = cfg
        .hosts
        .into_iter()
        .map(|h| {
            thread::spawn(move || {
                let start = Instant::now();
                let res = if h.ssh_target == "local" || h.key == "local" {
                    Command::new("uptime").output()
                } else if h.ssh_target.trim().is_empty() || h.ssh_target.trim().starts_with('-') {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "invalid ssh target",
                    ))
                } else {
                    Command::new("ssh")
                        .args([
                            "-o",
                            "ConnectTimeout=3",
                            "-o",
                            "BatchMode=yes",
                            "--",
                            h.ssh_target.trim(),
                            "uptime",
                        ])
                        .output()
                };
                let ms = start.elapsed().as_millis();
                match res {
                    Ok(o) if o.status.success() => {
                        let up = String::from_utf8_lossy(&o.stdout).trim().to_string();
                        (h.key, true, ms, up)
                    }
                    _ => (h.key, false, ms, "Unreachable".to_string()),
                }
            })
        })
        .collect();

    let results: Vec<_> = handles.into_iter().filter_map(|h| h.join().ok()).collect();
    spin.stop();

    println!(
        "\n{}╭─ 🛰️  SPAVN HEDEF SUNUCU RADARI (~/.spavn/config.json) ─────────────────────{}",
        CYAN, RESET
    );
    for (label, ok, ms, up) in results {
        let status = if ok {
            format!("{}🟢 ONLINE ({:>3}ms){}", GREEN, ms, RESET)
        } else {
            format!("{}🔴 OFFLINE        {}", RED, RESET)
        };
        println!(
            "{}│{} {:<17} │ {} │ {}{}{}",
            CYAN, RESET, label, status, DIM, up, RESET
        );
    }
    println!(
        "{}╰────────────────────────────────────────────────────────────────────────────{}",
        CYAN, RESET
    );
}

pub fn render_assistant_header(model_key: &str) {
    close_thinking_box_if_open();
    spinner_print(&format!(
        "\n{}╭─ {}⚡ SPAVN{} {}· {}{}{}\n",
        CYAN, BOLD, RESET, DIM, CYAN, model_key, RESET
    ));
}

/// Renders an inline image preview in iTerm2 / WezTerm via OSC 1337 (`\x1b]1337;File=...`).
pub fn render_inline_image_preview(img: &crate::router::DraggedImage) {
    pause_active_spinner();
    let kb = (img.size_bytes as f64 / 1024.0).max(0.1);
    let label = tr_en("Görsel Eklendi: ", "Image added: ");
    println!(
        "{}│{} {}🖼️  [{}{}{} {}({:.1} KB){}{}]{}",
        CYAN, RESET, GREEN, BOLD, label, img.filename, DIM, kb, RESET, GREEN, RESET
    );
    let term_prog = std::env::var("TERM_PROGRAM").unwrap_or_default();
    let lc_term = std::env::var("LC_TERMINAL").unwrap_or_default();
    if term_prog == "iTerm.app" || term_prog == "WezTerm" || lc_term == "iTerm2" {
        println!(
            "{}│{} \x1b]1337;File=inline=1;width=46;height=12;preserveAspectRatio=1:{}\x07",
            CYAN, RESET, img.base64
        );
        let _ = io::stdout().flush();
    }
    resume_active_spinner();
}

pub fn render_assistant_footer(
    model_key: &str,
    access_badge: &str,
    ttft_ms: u128,
    total_sec: f64,
    tok_per_sec: f64,
) {
    let speed_color = if tok_per_sec >= 40.0 {
        GREEN
    } else if tok_per_sec >= 18.0 {
        CYAN
    } else {
        DIM
    };
    spinner_print(&format!(
        "\r{}╰─{} {}✓ {}{} {}· {} · TTFT {}ms · {:.1}s · {}{:.1} tok/s{}\n",
        CYAN,
        RESET,
        GREEN,
        RESET,
        model_key,
        DIM,
        access_badge,
        ttft_ms,
        total_sec,
        speed_color,
        tok_per_sec,
        RESET
    ));
}

pub use crate::markdown::MarkdownStreamRenderer;

pub fn render_session_resume_preview(session_path: &Path, messages: &[ChatMessage]) {
    let fname = session_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let short_name = fname
        .trim_start_matches("session-")
        .trim_end_matches(".jsonl");
    let text_msgs: Vec<&ChatMessage> = messages
        .iter()
        .filter(|m| {
            (m.role == "user" || m.role == "assistant")
                && m.content
                    .as_deref()
                    .map(|s| !strip_internal_tags_for_display(s).is_empty())
                    .unwrap_or(false)
        })
        .collect();
    let last_user_preview = text_msgs
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .and_then(|m| m.content.as_deref())
        .map(strip_internal_tags_for_display)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains('╭') && !l.contains('╰') && !l.contains('│'))
        .collect::<Vec<_>>()
        .join(" ");
    let snippet: String = last_user_preview.chars().take(56).collect();
    let suffix = if snippet.is_empty() {
        String::new()
    } else if last_user_preview.chars().count() > 56 {
        format!(" · \"{}…\"", snippet)
    } else {
        format!(" · \"{}\"", snippet)
    };

    let (_, cols) = term_size();
    let full_w = cols.saturating_sub(2).max(6);
    let raw = format!(
        "{}╭─ 🗂️  {}{}{} {}({} {}{}){}",
        CYAN,
        BOLD,
        short_name,
        RESET,
        DIM,
        text_msgs.len(),
        tr_en("mesaj", "msgs"),
        suffix,
        RESET
    );
    let (trunc, _) = truncate_ansi_to_width(&raw, full_w);
    println!("\n{}", trunc);
}

#[cfg(test)]
mod recap_tests {
    use super::*;
    use crate::markdown::render_markdown_table;
    use crate::router::ChatMessage;

    #[test]
    fn recap_line_summarizes_latest_turn_and_ignores_system_only() {
        let sys_only = vec![ChatMessage::system("sys prompt")];
        assert!(build_session_recap_line(&sys_only, 100).is_none());

        let msgs = vec![
            ChatMessage::system("sys prompt"),
            ChatMessage::user("[SPAVN ROLE: CODER] Implement\n\nrecap özelliğini kodlayalım"),
            ChatMessage {
                role: "assistant".to_string(),
                content: Some(
                    "### Durum\n- **Idle Recap**: 6 saniye sonra alt dock'ta gösterilir."
                        .to_string(),
                ),
                reasoning_content: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            },
        ];
        let line = build_session_recap_line(&msgs, 120).expect("recap should be generated");
        assert!(line.contains("recap:"));
        assert!(line.contains("recap özelliğini kodlayalım"));
        assert!(line.contains("Durum"));
    }

    #[test]
    fn markdown_table_renders_box_borders_and_wraps_wide_cells() {
        let rows = vec![
            "| # | Dosya | Tespit Edilen Kusur | Uygulanan Çözüm |".to_string(),
            "|---|---|---|---|".to_string(),
            "| **1** | `src/hud.rs` | **Hızlı Düşünce Akışı:** `stream_thinking_delta` ve `spinner_print_locked` güncellendi. | Ortak `rebuild_spinner_dock_lines()` fonksiyonu çıkarıldı. |".to_string(),
            "| **2** | `src/router.rs` | Anthropic native akışında araç bildirimi eklendi. | `notify_tool_call_streaming` devreye alındı. |".to_string(),
        ];
        let rendered = render_markdown_table(&rows, 100);
        assert!(rendered.contains('╭'));
        assert!(rendered.contains('┬'));
        assert!(rendered.contains('┼'));
        assert!(rendered.contains('╰'));
        assert!(!rendered.contains("|---|"));
        for line in rendered.lines() {
            let (_, vw) = truncate_ansi_to_width(line, usize::MAX);
            assert!(
                vw <= 100,
                "table line visual width {} exceeded 100 cols: {}",
                vw,
                line
            );
        }
    }

    #[test]
    fn atomic_image_token_deletes_and_navigates_as_single_unit() {
        let s = "merhaba [🖼️ Screenshot 2026-11-04.png (136KB)] test";
        let mut chars: Vec<char> = s.chars().collect();
        let close_pos = chars.iter().position(|&c| c == ']').unwrap() + 1;
        let span = super::image_token_span_before_cursor(&chars, close_pos)
            .expect("should detect atomic image token before cursor");
        assert_eq!(
            super::image_token_span_at_cursor(&chars, span.0),
            Some(span)
        );
        chars.drain(span.0..span.1);
        let after: String = chars.into_iter().collect();
        assert_eq!(after, "merhaba  test");
    }

    #[test]
    fn zero_cost_live_tasks_sync_and_advance() {
        let _g = crate::live_task_test_lock();
        crate::clear_live_tasks();
        let plan =
            "Here is the plan:\n- [ ] Update config.rs\n- [ ] Refactor hud.rs\n- [ ] Run cargo test";
        crate::sync_live_tasks_from_text(plan);
        let tasks = crate::list_live_tasks();
        assert_eq!(tasks.len(), 3);
        assert_eq!(tasks[0].status, crate::LiveTaskStatus::InProgress);

        crate::advance_live_tasks_on_tool("edit", "src/config.rs");
        let tasks2 = crate::list_live_tasks();
        assert_eq!(tasks2[0].status, crate::LiveTaskStatus::Done);
        assert_eq!(tasks2[1].status, crate::LiveTaskStatus::InProgress);

        let bar = crate::format_live_tasks_compact_bar(100).expect("should render task bar");
        assert!(bar.contains("[1/3]"));
        crate::clear_live_tasks();
    }
}
