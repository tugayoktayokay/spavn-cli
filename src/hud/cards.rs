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
    if crate::hud::is_fullscreen_active() {
        crate::hud::fullscreen::invalidate_screen_diff();
        return;
    }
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

    let t = crate::hud::theme();
    let sep = format!(" {}·{} ", t.subtle, RESET);
    // Use `t.rgb_fg(...)` so macOS Terminal.app (ANSI-256) and `NO_COLOR=1` render cleanly
    // instead of emitting raw 24-bit TrueColor escapes.
    let logo_r1 = format!(
        "{}▛{}▀{}▚ {}▞{}▀{}▜{}",
        t.rgb_fg(180, 92, 255),
        t.rgb_fg(166, 96, 255),
        t.rgb_fg(148, 100, 255),
        t.rgb_fg(128, 118, 255),
        t.rgb_fg(118, 150, 255),
        t.rgb_fg(110, 185, 255),
        RESET
    );
    let logo_r2 = format!(
        "{}▀ {}▚{}{}✦\x1b[22m{}▞ {}▀{}",
        t.rgb_fg(166, 96, 255),
        t.rgb_fg(135, 140, 255),
        BOLD,
        t.rgb_fg(120, 237, 255),
        t.rgb_fg(118, 195, 255),
        t.rgb_fg(108, 150, 255),
        RESET
    );
    let logo_r3 = format!(
        "{}▙{}▄{}▞ {}▚{}▄{}▟{}",
        t.rgb_fg(148, 98, 255),
        t.rgb_fg(135, 102, 255),
        t.rgb_fg(125, 120, 255),
        t.rgb_fg(114, 165, 255),
        t.rgb_fg(108, 130, 255),
        t.rgb_fg(103, 95, 255),
        RESET
    );
    let brand_word = format!(
        "{}{}S{}P{}A{}V{}N{}",
        BOLD,
        t.rgb_fg(180, 92, 255),
        t.rgb_fg(156, 98, 255),
        t.rgb_fg(132, 112, 255),
        t.rgb_fg(118, 162, 255),
        t.rgb_fg(120, 237, 255),
        RESET
    );
    let row1_info = format!(
        "{} {}{}v{}{}{}{}Autonomous Engineering Harness{}",
        brand_word,
        t.accent_soft,
        BOLD,
        env!("CARGO_PKG_VERSION"),
        RESET,
        sep,
        t.muted,
        RESET
    );
    let linked_cwd = crate::ansi::osc8_file_link(cwd, None, &short_cwd);
    let row2_info = if let Some(br) = git_branch {
        format!(
            "{}▸{} {}{}{}{}{}⎇ {}{}",
            t.accent, RESET, t.link, linked_cwd, RESET, sep, t.success, br, RESET
        )
    } else {
        format!("{}▸{} {}{}{}", t.accent, RESET, t.link, linked_cwd, RESET)
    };
    let row3_info = format!(
        "{}◇{} {}{}{}",
        t.subtle, RESET, t.muted, short_session, RESET
    );

    let in_mux = std::env::var_os("TMUX").is_some() || std::env::var_os("STY").is_some();
    let term_prog = std::env::var("TERM_PROGRAM").unwrap_or_default();
    let lc_term = std::env::var("LC_TERMINAL").unwrap_or_default();
    let supports_kitty_gfx = !in_mux
        && (term_prog.eq_ignore_ascii_case("ghostty")
            || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
            || std::env::var_os("KITTY_WINDOW_ID").is_some()
            || term_prog.eq_ignore_ascii_case("kitty"));
    let supports_osc1337 =
        !in_mux && (term_prog == "iTerm.app" || term_prog == "WezTerm" || lc_term == "iTerm2");

    let (_, cols) = term_size();
    println!();
    if supports_kitty_gfx {
        const LOGO_PNG_B64: &str = include_str!("logo_b64.txt");
        let b64 = LOGO_PNG_B64.trim();
        let info_w = cols.saturating_sub(11).max(20);
        let (r1, _) = truncate_ansi_to_width(&row1_info, info_w);
        let (r2, _) = truncate_ansi_to_width(&row2_info, info_w);
        let (r3, _) = truncate_ansi_to_width(&row3_info, info_w);
        // Kitty Graphics Protocol (Ghostty / Kitty): transmit PNG in <=4096B chunks with
        // `c=6,r=3` cell box, `C=1` (keep cursor on top row), and `q=2` (suppress OK reply).
        let mut seq = String::from("  ");
        let bytes = b64.as_bytes();
        let mut offset = 0usize;
        while offset < bytes.len() {
            let end = (offset + 4096).min(bytes.len());
            let chunk = &b64[offset..end];
            let more = if end < bytes.len() { 1 } else { 0 };
            if offset == 0 {
                seq.push_str(&format!(
                    "\x1b_Ga=T,f=100,c=6,r=3,C=1,q=2,m={};{}\x1b\\",
                    more, chunk
                ));
            } else {
                seq.push_str(&format!("\x1b_Gm={};{}\x1b\\", more, chunk));
            }
            offset = end;
        }
        print!(
            "{}\x1b[10G{}\r\n\x1b[10G{}\r\n\x1b[10G{}\r\n",
            seq, r1, r2, r3
        );
    } else if supports_osc1337 {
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
    if crate::hud::is_fullscreen_active() {
        crate::hud::fullscreen::invalidate_screen_diff();
        return;
    }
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
            let (_, term_cols) = term_size();
            print!(
                "{}",
                crate::hud::render_user_message_block(&clean, "", &[], term_cols)
            );
        } else if m.role == "assistant" {
            let clean = raw_content.trim();
            if clean.is_empty() {
                continue;
            }
            render_assistant_header(&endpoint.key);
            let mut md = MarkdownStreamRenderer::new();
            md.push_replay(clean);
            md.finish();
        }
    }
    let _ = io::stdout().flush();
}

/// Fast O(viewport) live preview used on the borrowed alternate screen during an active
/// drag-resize burst. Renders only the newest messages at `(rows, cols)`, clips to the visual
/// tail that fits above the bottom dock, and leaves `\x1b[?2026h` open so `render_inline_dock`
/// can paint the dock and close `\x1b[?2026l` in a single tear-free synchronized frame.
#[allow(clippy::too_many_arguments)]
pub fn render_resize_borrow_viewport(
    endpoint: &ModelEndpoint,
    access: AccessMode,
    default_host: &str,
    cwd: &str,
    session_name: &str,
    messages: &[crate::router::ChatMessage],
    rows: usize,
    cols: usize,
) {
    print!("\x1b[?2026h\x1b[?25l\x1b[2J\x1b[H");
    let visible_msgs: Vec<&crate::router::ChatMessage> = messages
        .iter()
        .skip(1)
        .filter(|m| m.role == "user" || m.role == "assistant")
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();

    if visible_msgs.is_empty() {
        render_welcome_header(endpoint, access, default_host, cwd, session_name);
        return;
    }

    let safe_cols = cols.max(20);
    let mut rendered = String::new();
    for m in visible_msgs {
        let Some(raw_content) = &m.content else {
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
            rendered.push_str(&crate::hud::render_user_message_block(
                &clean,
                "",
                &[],
                safe_cols,
            ));
        } else if m.role == "assistant" {
            let clean = raw_content.trim();
            if clean.is_empty() {
                continue;
            }
            let t = crate::hud::theme();
            rendered.push_str(&format!(
                "\n  {}✦{} {}{}{}\n",
                t.accent, RESET, BOLD, endpoint.key, RESET
            ));
            rendered.push_str(&MarkdownStreamRenderer::render_to_string(clean));
            if !rendered.ends_with('\n') {
                rendered.push('\n');
            }
        }
    }

    if rendered.is_empty() {
        render_welcome_header(endpoint, access, default_host, cwd, session_name);
        return;
    }

    // Reserve bottom rows for the inline dock so the alternate screen never scrolls.
    let avail_rows = rows.saturating_sub(5).max(1);
    let all_lines: Vec<&str> = rendered.lines().collect();
    let mut used_rows = 0usize;
    let mut start_idx = all_lines.len();
    for (idx, line) in all_lines.iter().enumerate().rev() {
        let w = visible_width(line);
        let wrapped = if w == 0 { 1 } else { w.div_ceil(safe_cols) };
        if used_rows + wrapped > avail_rows && start_idx < all_lines.len() {
            break;
        }
        used_rows += wrapped;
        start_idx = idx;
    }

    let tail = all_lines[start_idx..].join("\r\n");
    print!("{}", tail);
}

/// Boxed upgrade notice for the welcome banner and the input loop.
///
/// Prints nothing unless a newer release was actually found, so the caller can render it
/// unconditionally. The wording carries the exact command for the channel this binary was
/// installed from, so the user never has to look it up.
pub fn render_update_notice(info: &crate::update::UpdateInfo) {
    let hint = if info.command == "spavn update" {
        "/update"
    } else {
        info.command.as_str()
    };
    if crate::hud::is_fullscreen_active() {
        crate::hud::push_notice(&format!(
            "↑ {}: v{} → v{} ({})",
            tr_en("Yeni SPAVN sürümü", "New SPAVN version"),
            info.current,
            info.latest,
            hint
        ));
        return;
    }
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
        let linked_url = crate::ansi::osc8_styled_link(&info.url, &info.url, "");
        println!("{}│{}  {}{}", YELLOW, RESET, linked_url, RESET);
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
        crate::hud::emit_line(&format!(
            "{}ℹ️  External quota script is not defined (~/.spavn/config.json -> quota_full_script). For BYOK provider status, use the `/byok` command.{}",
            YELLOW, RESET
        ));
        return;
    };
    let script_path = expand_user_path(script_raw);
    if !script_path.exists() {
        crate::hud::emit_line(&format!(
            "{}Quota script not found: {}{}",
            YELLOW,
            script_path.display(),
            RESET
        ));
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
        crate::hud::emit_line(&format!("{}Could not fetch quota info.{}", RED, RESET));
        return;
    };
    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&o.stdout) else {
        crate::hud::emit_line(&format!(
            "{}Rate limit response could not be parsed.{}",
            RED, RESET
        ));
        return;
    };

    let (_, cols) = term_size();
    let panel_w = cols.saturating_sub(2).clamp(32, 82);
    let top_dash = panel_w.saturating_sub(30);
    let mut lines_out = Vec::new();
    lines_out.push(format!(
        "{}╭─ 🔋 SPAVN RATE LIMIT PANEL {}{}",
        CYAN,
        "─".repeat(top_dash),
        RESET
    ));
    if let Some(arr) = parsed.as_array() {
        for acc in arr {
            let email = acc.get("email").and_then(|v| v.as_str()).unwrap_or("?");
            let active = acc.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
            let badge = if active { "🟢 [ACTIVE]" } else { "⚪" };
            lines_out.push(format!(
                "{}│{} {} {}{}{}",
                CYAN, RESET, badge, BOLD, email, RESET
            ));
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
                            lines_out.push(format!(
                                "{}│{}    ├─ {:<18} {:<26} {} {:>5.1}%",
                                CYAN,
                                RESET,
                                gname,
                                bname,
                                bar_for_pct(pct),
                                pct
                            ));
                        }
                    }
                }
            }
        }
    }
    lines_out.push(format!(
        "{}╰{}{}",
        CYAN,
        "─".repeat(panel_w.saturating_sub(1)),
        RESET
    ));
    crate::hud::emit_line(&lines_out.join("\n"));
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

    let (_, cols) = term_size();
    let panel_w = cols.saturating_sub(2).clamp(36, 82);
    let top_dash = panel_w.saturating_sub(56);
    let mut lines_out = Vec::new();
    lines_out.push(format!(
        "{}╭─ 🛰️  SPAVN HEDEF SUNUCU RADARI (~/.spavn/config.json) {}{}",
        CYAN,
        "─".repeat(top_dash),
        RESET
    ));
    for (label, ok, ms, up) in results {
        let status = if ok {
            format!("{}🟢 ONLINE ({:>3}ms){}", GREEN, ms, RESET)
        } else {
            format!("{}🔴 OFFLINE        {}", RED, RESET)
        };
        let row = format!(
            "{}│{} {:<17} │ {} │ {}{}{}",
            CYAN, RESET, label, status, DIM, up, RESET
        );
        let (trunc, _) = truncate_ansi_to_width(&row, panel_w);
        lines_out.push(trunc);
    }
    lines_out.push(format!(
        "{}╰{}{}",
        CYAN,
        "─".repeat(panel_w.saturating_sub(1)),
        RESET
    ));
    crate::hud::emit_line(&lines_out.join("\n"));
}

pub fn render_assistant_header(model_key: &str) {
    close_thinking_box_if_open();
    let t = crate::hud::theme();
    spinner_print(&format!(
        "\n{}✦{} {}{}spavn{} {}·{} {}{}{}\n",
        t.accent, RESET, BOLD, t.text, RESET, t.subtle, RESET, t.accent_soft, model_key, RESET
    ));
}

/// Renders an inline image preview in iTerm2 / WezTerm via OSC 1337 (`\x1b]1337;File=...`).
pub fn render_inline_image_preview(img: &crate::router::DraggedImage) {
    if crate::hud::is_fullscreen_active() {
        // In Full-Screen TUI mode, inline images are rendered inside the compositor viewport
        // via OMP-style reserved rows + OSC 1337 so stdout never scrolls over the composer.
        let kb = (img.size_bytes as f64 / 1024.0).max(0.1);
        crate::hud::push_notice(&format!("🖼️ {} ({:.1} KB)", img.filename, kb));
        return;
    }
    pause_active_spinner();
    let kb = (img.size_bytes as f64 / 1024.0).max(0.1);
    let label = tr_en("Görsel Eklendi: ", "Image added: ");
    println!(
        "{}│{} {}🖼️  [{}{}{} {}({:.1} KB){}{}]{}",
        CYAN, RESET, GREEN, BOLD, label, img.filename, DIM, kb, RESET, GREEN, RESET
    );
    let in_mux = std::env::var_os("TMUX").is_some() || std::env::var_os("STY").is_some();
    let term_prog = std::env::var("TERM_PROGRAM").unwrap_or_default();
    let lc_term = std::env::var("LC_TERMINAL").unwrap_or_default();
    let supports_kitty = !in_mux
        && (term_prog.eq_ignore_ascii_case("ghostty")
            || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
            || std::env::var_os("KITTY_WINDOW_ID").is_some()
            || term_prog.eq_ignore_ascii_case("kitty"));
    if supports_kitty && img.mime.eq_ignore_ascii_case("image/png") {
        let b64 = img.base64.trim();
        let bytes = b64.as_bytes();
        print!("{}│{} ", CYAN, RESET);
        let mut offset = 0usize;
        while offset < bytes.len() {
            let end = (offset + 4096).min(bytes.len());
            let chunk = &b64[offset..end];
            let more = if end < bytes.len() { 1 } else { 0 };
            if offset == 0 {
                print!("\x1b_Ga=T,f=100,c=46,r=12,q=2,m={};{}\x1b\\", more, chunk);
            } else {
                print!("\x1b_Gm={};{}\x1b\\", more, chunk);
            }
            offset = end;
        }
        println!();
        let _ = io::stdout().flush();
    } else if !in_mux && (term_prog == "iTerm.app" || term_prog == "WezTerm" || lc_term == "iTerm2")
    {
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
    crate::hud::fullscreen::record_turn_speed(tok_per_sec, ttft_ms);
    let t = crate::hud::theme();
    let speed_color = if tok_per_sec >= 40.0 {
        t.success
    } else if tok_per_sec >= 18.0 {
        t.accent
    } else {
        t.muted
    };
    let clean_access = crate::hud::clean_badge_label(access_badge);
    let ttft_fmt = crate::hud::toolcard::format_duration_ms(ttft_ms);
    let sep = format!(" {}·{} ", t.subtle, t.muted);
    spinner_print(&format!(
        "\r{}✓{} {}{}{}{}{}ttft {}{}{:.1}s{}{}{:.1} tok/s{}\n",
        t.success,
        RESET,
        t.muted,
        model_key,
        sep,
        clean_access,
        sep,
        ttft_fmt,
        sep,
        total_sec,
        sep,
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
    crate::hud::emit_line(&trunc);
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
