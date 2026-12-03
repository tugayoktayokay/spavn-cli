use crate::config::{self, is_en, tr_en};
use crate::hud::{
    self, build_session_recap_line, fetch_quick_quota_line, interactive_provider_login,
    interactive_queue_manager, interactive_select_access, interactive_select_host,
    interactive_select_language, interactive_select_model, interactive_select_role,
    interactive_select_session, interactive_select_skill, render_fleet_radar,
    render_full_quota_card, render_session_resume_preview, render_update_notice,
    render_welcome_header, reset_scroll_region, select_interactive_menu, set_idle_recap,
    setup_scroll_region, term_size, toggle_idle_recap, MenuItem, QueueAction,
};
use crate::memory::cached_system_prompt;
use crate::router::{resolve_endpoint, ChatMessage, ModelEndpoint};
use crate::session::{
    append_message, fork_session, load_session, load_session_model, new_session_path,
    perform_manual_compact, rewrite_session, save_session_model,
};
use crate::skills::{
    discover_skills, load_skill_content, remove_custom_skill, render_skills_panel,
    save_custom_skill,
};
use crate::spavn_engine::{
    add_goal, add_pin, complete_goal, remove_pin, render_audit_panel, render_goals_panel,
    render_janitor_panel, render_pins_panel, render_repo_wiki, AgentPhase, AgentRoleKey,
};
use crate::state::{push_queued_message, queued_message_count};
use crate::tools::{AccessMode, ToolContext};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

const CYAN: &str = "\x1b[36m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const MAGENTA: &str = "\x1b[35m";
const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";

pub enum SlashOutcome {
    Handled,
    ExitLoop,
    NotSlash,
}

/// Model switch can flip local/cloud, so rebuild the system prompt to match.
fn refresh_system_prompt(
    cwd: &str,
    endpoint: &ModelEndpoint,
    session_file: &PathBuf,
    messages: &mut [ChatMessage],
) {
    if let Some(first) = messages.first_mut().filter(|m| m.role == "system") {
        *first = ChatMessage::system(cached_system_prompt(cwd, endpoint.wants_compact_prompt()));
        rewrite_session(session_file, messages);
    }
}

/// Copies `src` onto a fresh inode beside `dest`, ad-hoc signs it on macOS, then renames it into
/// place. Writing over the inode `dest` already points at leaves a stale code signature in the
/// kernel cache, and the next `execve()` of that path is killed before `main()` runs.
pub(crate) fn stage_binary(src: &Path, dest: &Path) -> bool {
    let Some(parent) = dest.parent() else {
        return false;
    };
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("spavn");
    let tmp = parent.join(format!(".{}.tmp.{}", name, std::process::id()));
    if std::fs::copy(src, &tmp).is_err() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        for (cmd, args) in [("codesign", &["-s", "-", "-f"][..]), ("xattr", &["-c"][..])] {
            let _ = std::process::Command::new(cmd)
                .args(args)
                .arg(&tmp)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    if std::fs::rename(&tmp, dest).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// Points `spvn` at `spavn` as a symlink, matching `install.sh`, and also keeps
/// `~/bin/spavn` and `~/bin/spvn` symlinked to the canonical `~/.local/bin/spavn` binary
/// if `~/bin` exists on `PATH`, preventing stale copies with invalidated macOS kernel vnode signatures.
pub(crate) fn link_alias(binary: &Path) {
    let user_bin = std::env::var("HOME")
        .ok()
        .map(|home| PathBuf::from(home).join("bin"));
    link_alias_in(binary, user_bin.as_deref());
}

/// [`link_alias`] with the `~/bin` directory passed in. Tests hand over their own directory (or
/// `None`), so a test run can never repoint the entries in the real `~/bin`.
fn link_alias_in(binary: &Path, user_bin: Option<&Path>) {
    let Some(parent) = binary.parent() else {
        return;
    };
    let alias = parent.join("spvn");
    let _ = std::fs::remove_file(&alias);
    #[cfg(unix)]
    let _ = std::os::unix::fs::symlink(binary, &alias);
    #[cfg(not(unix))]
    let _ = std::fs::copy(binary, &alias);

    #[cfg(unix)]
    if let Some(user_bin) = user_bin.filter(|dir| dir.is_dir() && *dir != parent) {
        for name in ["spavn", "spvn"] {
            let target = user_bin.join(name);
            if target.exists() || target.symlink_metadata().is_ok() {
                let _ = std::fs::remove_file(&target);
                let _ = std::os::unix::fs::symlink(binary, &target);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = user_bin;
}

/// True when `path` really execs, checked with `--version`.
///
/// staging plus a probe is what keeps a broken install from costing the session: without it the
/// loop execs the bad path and the terminal reports nothing but `[1] killed`.
pub(crate) fn probe_binary(path: &Path) -> bool {
    let mut child = match std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                return false;
            }
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Mutable session state every slash-command handler works on. Callers (terminal loop, bridge,
/// tests) build one per command instead of threading eleven `&mut` parameters.
pub struct SlashCtx<'a> {
    pub cwd: &'a str,
    pub endpoint: &'a mut ModelEndpoint,
    pub ctx: &'a mut ToolContext,
    pub active_phase: &'a mut AgentPhase,
    pub active_role: &'a mut AgentRoleKey,
    pub show_thinking: &'a mut bool,
    pub quota_badge: &'a mut String,
    pub prefill_input: &'a mut Option<String>,
    pub session_file: &'a mut PathBuf,
    pub session_name: &'a mut String,
    pub messages: &'a mut Vec<ChatMessage>,
}

/// One slash command: `Some(outcome)` when it recognised `input`, `None` to try the next handler.
type SlashHandler = fn(&mut SlashCtx<'_>, &str) -> Option<SlashOutcome>;

/// Tried in order; the first handler that recognises the input wins, so more specific commands
/// (`/model default`) must stay ahead of their general form (`/model <key>`).
static SLASH_HANDLERS: &[SlashHandler] = &[
    cmd_exit,
    cmd_reload,
    cmd_byok,
    cmd_lang,
    cmd_lang_switch,
    cmd_queue_list,
    cmd_queue_clear,
    cmd_queue_pop,
    cmd_queue_add,
    cmd_skills,
    cmd_skill_add,
    cmd_skill_show,
    cmd_skill_rm,
    cmd_access,
    cmd_access_set,
    cmd_plan,
    cmd_model_picker,
    cmd_model_default,
    cmd_model_set,
    cmd_host,
    cmd_host_set,
    cmd_quota,
    cmd_fleet,
    cmd_bench,
    cmd_copy,
    cmd_diff,
    cmd_commit,
    cmd_undo,
    cmd_todo,
    cmd_think,
    cmd_recap,
    cmd_compact,
    cmd_compact_focus,
    cmd_resume,
    cmd_new,
    cmd_fork,
    cmd_role_shortcuts,
    cmd_role,
    cmd_role_set,
    cmd_janitor,
    cmd_audit,
    cmd_audit_file,
    cmd_blame_panel,
    cmd_wiki,
    cmd_pins,
    cmd_pin_add,
    cmd_unpin,
    cmd_goals,
    cmd_goal_done,
    cmd_goal_add,
    cmd_clear,
    cmd_jobs,
    cmd_update,
    cmd_help,
];

fn cmd_exit(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if matches!(
        input,
        "/exit" | "/quit" | "/x" | ":q" | ":wq" | "q!" | "exit" | "quit"
    ) {
        reset_scroll_region();
        return Some(SlashOutcome::ExitLoop);
    }
    None
}

fn cmd_reload(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let ctx = &mut *c.ctx;
    let active_phase = &mut *c.active_phase;
    let session_file = &mut *c.session_file;
    let messages = &mut *c.messages;
    if input == "/reload" || input == "/r" || input == "/reload bin" || input == "/rb" {
        crate::tools::mcp_subagent::invalidate_mcp_discovery_cache();
        crate::memory::invalidate_system_prompt_cache();
        if !messages.is_empty() {
            messages.retain(|m| {
                !(m.role == "assistant"
                    && m.tool_calls.is_none()
                    && m.content
                        .as_deref()
                        .map(|c| c.contains("DSML") && c.contains("invoke"))
                        .unwrap_or(false))
            });
            if !messages.is_empty() {
                messages[0] =
                    ChatMessage::system(cached_system_prompt(cwd, endpoint.wants_compact_prompt()));
                rewrite_session(session_file, messages);
            }
        }
        reset_scroll_region();
        let skill_count = discover_skills().len();
        println!(
            "\n{}🔄 [SPAVN Live Reload]: Binary, system core and {} skills reloaded with session preserved...{}",
            GREEN, skill_count, RESET
        );
        let exe_path = {
            let home = std::env::var("HOME").unwrap_or_default();
            let home_bin = PathBuf::from(&home).join(".local/bin/spavn");
            let cwd_release_bin = PathBuf::from(cwd).join("target/release/spavn");
            let dev_release_bin = PathBuf::from(&home).join("apps/spavn-cli/target/release/spavn");
            let release_bin = if cwd_release_bin.exists() {
                cwd_release_bin
            } else {
                dev_release_bin
            };
            // If a newer release binary exists, stage it on a fresh inode, ad-hoc sign it, then
            // rename it over the installed path. Writing over the existing inode leaves a stale
            // code signature in the kernel cache and `execve()` is killed outright — and `spvn`
            // must stay a symlink to `spavn`, because a second copy is a second inode that can go
            // stale on its own.
            let candidate = if release_bin.exists() {
                let rel_mtime = std::fs::metadata(&release_bin)
                    .and_then(|m| m.modified())
                    .ok();
                let home_mtime = std::fs::metadata(&home_bin).and_then(|m| m.modified()).ok();
                if rel_mtime >= home_mtime {
                    &release_bin
                } else if home_bin.exists() {
                    &home_bin
                } else {
                    &release_bin
                }
            } else {
                &home_bin
            };
            if candidate.exists() && home_bin.parent().map(|p| p.exists()).unwrap_or(false) {
                if stage_binary(candidate, &home_bin) {
                    link_alias(&home_bin);
                    if probe_binary(&home_bin) {
                        home_bin
                    } else {
                        // The new binary does not exec (stale or broken signature). Keep this
                        // session alive on the running image instead of exec'ing into a kill.
                        eprintln!(
                            "{}⚠ {} {} {}",
                            YELLOW,
                            home_bin.display(),
                            tr_en(
                                "çalıştırılamıyor, mevcut binary ile devam ediliyor.",
                                "cannot exec, continuing on the running binary."
                            ),
                            RESET
                        );
                        std::env::current_exe().unwrap_or_else(|_| PathBuf::from("spavn"))
                    }
                } else {
                    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("spavn"))
                }
            } else {
                std::env::current_exe().unwrap_or_else(|_| PathBuf::from("spavn"))
            }
        };
        let access_str = match ctx.access {
            AccessMode::Safe => "safe",
            AccessMode::Auto => "auto",
            AccessMode::Sovereign => "sovereign",
        };
        let session_path_str = session_file.to_string_lossy().to_string();
        let reload_args = [
            "-s",
            &session_path_str,
            "-m",
            &endpoint.key,
            "-a",
            access_str,
            "-P",
            active_phase.as_str(),
            "--host",
            &ctx.default_host,
        ];
        #[cfg(unix)]
        {
            let _ = std::process::Command::new(&exe_path)
                .args(reload_args)
                .exec();
        }
        #[cfg(not(unix))]
        {
            if let Ok(mut child) = std::process::Command::new(&exe_path)
                .args(reload_args)
                .spawn()
            {
                let _ = child.wait();
                std::process::exit(0);
            }
        }
        return Some(SlashOutcome::ExitLoop);
    }
    None
}

fn cmd_byok(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let session_file = &mut *c.session_file;
    let messages = &mut *c.messages;
    if matches!(
        input,
        "/byok" | "/b" | "/keys" | "/login" | "/provider" | "/providers" | "/connect" | "/auth"
    ) || input.starts_with("/login ")
        || input.starts_with("/provider ")
        || input.starts_with("/connect ")
    {
        let pre = input
            .strip_prefix("/login ")
            .or_else(|| input.strip_prefix("/provider "))
            .or_else(|| input.strip_prefix("/connect "))
            .map(str::trim);
        if let Some(chosen_model) = interactive_provider_login(pre) {
            *endpoint = resolve_endpoint(&chosen_model);
            save_session_model(session_file, &endpoint.key);
            refresh_system_prompt(cwd, endpoint, session_file, messages);
            println!(
                "\n{}🧠 Active Model Selected: {}{}{}",
                GREEN, BOLD, endpoint.label, RESET
            );
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_lang(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let messages = &mut *c.messages;
    if matches!(input, "/lang" | "/language" | "/dil") {
        if let Some(chosen_lang) = interactive_select_language() {
            if !messages.is_empty() {
                messages[0] =
                    ChatMessage::system(cached_system_prompt(cwd, endpoint.wants_compact_prompt()));
            }
            let label = if chosen_lang == "en" {
                "🇬🇧 English (EN)"
            } else {
                tr_en("🇹🇷 Türkçe (TR)", "🇹🇷 Turkish (TR)")
            };
            println!(
                "\n{}🌐 {}: {}{}{}",
                GREEN,
                tr_en(
                    "Arayüz ve Ajan Dili Güncellendi",
                    "Interface & Agent Language Updated"
                ),
                BOLD,
                label,
                RESET
            );
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_lang_switch(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let messages = &mut *c.messages;
    if input == "/en" || input == "/tr" {
        let lang = input.trim_start_matches('/').to_string();
        let _ = config::update_user_config(|cfg| cfg.language = lang);
        if !messages.is_empty() {
            messages[0] =
                ChatMessage::system(cached_system_prompt(cwd, endpoint.wants_compact_prompt()));
        }
        println!(
            "\n{}🌐 {}: {}{}{}",
            GREEN,
            tr_en("Dil Güncellendi", "Language Updated"),
            BOLD,
            if is_en() {
                "🇬🇧 English (EN)"
            } else {
                tr_en("🇹🇷 Türkçe (TR)", "🇹🇷 Turkish (TR)")
            },
            RESET
        );
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_queue_list(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let prefill_input = &mut *c.prefill_input;
    if input == "/queue" || input == "/qlist" || input == "/qedit" {
        if let QueueAction::EditMessage(msg_to_edit) = interactive_queue_manager() {
            *prefill_input = Some(msg_to_edit);
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_queue_clear(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if matches!(
        input,
        "/queue clear" | "/qclear" | "/queue cancel" | "/qcancel"
    ) {
        crate::clear_queued_messages();
        crate::clear_steer_messages();
        println!(
            "\n{}🗑️  {}{}",
            GREEN,
            tr_en(
                "Bekleyen tüm kuyruk ve canlı müdahale mesajları iptal edildi.",
                "All queued and live-steer messages have been cancelled."
            ),
            RESET
        );
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_queue_pop(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let prefill_input = &mut *c.prefill_input;
    if matches!(input, "/queue pop" | "/qpop" | "/queue edit") {
        if let Some((_, popped)) = crate::pop_last_pending_message() {
            *prefill_input = Some(popped);
        } else {
            println!(
                "\n{}{}{}",
                YELLOW,
                tr_en(
                    "Kuyrukta düzenlenecek mesaj yok.",
                    "No queued message to edit."
                ),
                RESET
            );
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_queue_add(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if let Some(rest) = input.strip_prefix("/queue ") {
        push_queued_message(rest.trim().to_string());
        println!(
            "\n{}📥 {}: #{}: {}{}",
            GREEN,
            tr_en("Mesaj kuyruğa eklendi", "Message added to queue"),
            queued_message_count(),
            rest.trim(),
            RESET
        );
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_skills(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let session_file = &mut *c.session_file;
    let messages = &mut *c.messages;
    if input == "/skills" || input == "/skill" || input == "/s" {
        if let Some(chosen_skill) = interactive_select_skill() {
            if let Some((entry, content)) = load_skill_content(&chosen_skill) {
                let skill_msg = ChatMessage::user(format!(
                    "<active_skill name=\"{}\" path=\"{}\">\n{}\n</active_skill>\n(The above @{} skill was loaded into the session.)",
                    entry.name,
                    entry.path.display(),
                    content.trim(),
                    entry.name
                ));
                append_message(session_file, &skill_msg);
                messages.push(skill_msg);
                println!(
                    "\n{}🧩 Skill loaded into active session: @{}{}{} ({})",
                    GREEN, BOLD, entry.name, RESET, entry.summary
                );
            }
        } else {
            render_skills_panel();
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_skill_add(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if let Some(rest) = input.strip_prefix("/skill add ") {
        let mut parts = rest.splitn(2, ' ');
        let name = parts.next().unwrap_or("").trim();
        let rules = parts.next().unwrap_or("").trim();
        if name.is_empty() || rules.is_empty() {
            println!(
                "{}{}{}",
                YELLOW,
                tr_en(
                    "Kullanım: /skill add <ad> <talimat/kural metni>",
                    "Usage: /skill add <name> <instruction/rule text>"
                ),
                RESET
            );
        } else {
            match save_custom_skill(name, rules) {
                Ok(p) => println!(
                    "\n{}🧩 Yetenek kaydedildi: @{} ({}){}",
                    GREEN,
                    name.trim_start_matches('@'),
                    p.display(),
                    RESET
                ),
                Err(e) => println!("\n{}✗ Hata: {}{}", RED, e, RESET),
            }
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_skill_show(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if let Some(rest) = input.strip_prefix("/skill show ") {
        if let Some((entry, content)) = load_skill_content(rest) {
            println!(
                "\n{}╭─ 🧩 @{} ({}) ──────────────────────────────────────────{}",
                CYAN,
                entry.name,
                entry.path.display(),
                RESET
            );
            for l in content.lines().take(40) {
                println!("{}│{} {}", CYAN, RESET, l);
            }
            println!(
                "{}╰────────────────────────────────────────────────────────────{}",
                CYAN, RESET
            );
        } else {
            println!("\n{}Skill not found: {}{}", YELLOW, rest, RESET);
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_skill_rm(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if let Some(rest) = input.strip_prefix("/skill rm ") {
        match remove_custom_skill(rest) {
            Ok(()) => println!("\n{}🗑️  Yetenek silindi: @{}{}", GREEN, rest.trim(), RESET),
            Err(e) => println!("\n{}✗ {}{}", YELLOW, e, RESET),
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_access(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let ctx = &mut *c.ctx;
    if input == "/access" || input == "/a" {
        if let Some(chosen_access) = interactive_select_access(ctx.access) {
            ctx.access = chosen_access;
            println!(
                "\n{}🛡️  Access Mode Selected: {}{}{}",
                GREEN,
                BOLD,
                ctx.access.badge(),
                RESET
            );
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_access_set(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let ctx = &mut *c.ctx;
    if let Some(rest) = input.strip_prefix("/access ") {
        if let Some(m) = AccessMode::parse_alias(rest) {
            ctx.access = m;
            println!(
                "\n{}🛡️  Access Mode Set: {}{}{}",
                GREEN,
                BOLD,
                ctx.access.badge(),
                RESET
            );
        } else {
            println!(
                "{}{}{}",
                YELLOW,
                tr_en(
                    "Kullanım: /access <safe | auto | sovereign>",
                    "Usage: /access <safe | auto | sovereign>"
                ),
                RESET
            );
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_plan(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let ctx = &mut *c.ctx;
    let active_phase = &mut *c.active_phase;
    if input.eq_ignore_ascii_case("/plan")
        || input.eq_ignore_ascii_case("/code")
        || input.eq_ignore_ascii_case("/act")
    {
        let next = if input.eq_ignore_ascii_case("/plan") {
            AgentPhase::Plan
        } else {
            AgentPhase::Code
        };
        if next != *active_phase {
            *active_phase = next;
            ctx.phase = next;
            if next == AgentPhase::Plan {
                println!(
                    "\n{}📐 PLAN — read-only: write/edit/bash locked. Write the plan; the user opens it with /code.{}",
                    MAGENTA, RESET
                );
            } else {
                println!(
                    "\n{}💻 CODE — changes open; refer to the plan above.{}",
                    GREEN, RESET
                );
            }
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_model_picker(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let ctx = &mut *c.ctx;
    let session_file = &mut *c.session_file;
    let session_name = &mut *c.session_name;
    let messages = &mut *c.messages;
    if input == "/model" || input == "/m" || input == "/models" || input == "/local" {
        let local_first = input == "/local";
        if let Some(chosen_model) = interactive_select_model(&endpoint.key, local_first) {
            *endpoint = resolve_endpoint(&chosen_model);
            save_session_model(session_file, &endpoint.key);
            refresh_system_prompt(cwd, endpoint, session_file, messages);
            println!(
                "\n{}🧠 Active Model Selected: {}{}{}",
                GREEN, BOLD, endpoint.label, RESET
            );
            render_welcome_header(endpoint, ctx.access, &ctx.default_host, cwd, session_name);
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_model_default(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let endpoint = &mut *c.endpoint;
    if input == "/model default" || input == "/default" {
        let key = endpoint.key.clone();
        match config::update_user_config(|cfg| cfg.default_model = key) {
            Ok(()) => println!(
                "\n{}📌 {}: {}{}{}",
                GREEN,
                tr_en(
                    "Yeni oturumların varsayılan modeli",
                    "Default model for new sessions"
                ),
                BOLD,
                endpoint.label,
                RESET
            ),
            Err(e) => println!("\n{}✗ {}{}", RED, e, RESET),
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_model_set(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let ctx = &mut *c.ctx;
    let session_file = &mut *c.session_file;
    let session_name = &mut *c.session_name;
    let messages = &mut *c.messages;
    if let Some(rest) = input.strip_prefix("/model ") {
        *endpoint = resolve_endpoint(rest);
        save_session_model(session_file, &endpoint.key);
        refresh_system_prompt(cwd, endpoint, session_file, messages);
        println!(
            "\n{}🧠 Active Model: {}{}{}",
            GREEN, BOLD, endpoint.label, RESET
        );
        render_welcome_header(endpoint, ctx.access, &ctx.default_host, cwd, session_name);
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_host(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let ctx = &mut *c.ctx;
    if input == "/host" || input == "/h" {
        if let Some(chosen_host) = interactive_select_host(&ctx.default_host) {
            ctx.default_host = chosen_host;
            println!(
                "\n{}🖥️  Default Target Device Selected: {}{}{}",
                MAGENTA, BOLD, ctx.default_host, RESET
            );
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_host_set(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let ctx = &mut *c.ctx;
    if let Some(rest) = input.strip_prefix("/host ") {
        ctx.default_host = rest.trim().to_string();
        println!(
            "\n{}🖥️  Default Target Device: {}{}{}",
            MAGENTA, BOLD, ctx.default_host, RESET
        );
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_quota(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let quota_badge = &mut *c.quota_badge;
    if input == "/quota" || input == "/q" {
        render_full_quota_card();
        *quota_badge = fetch_quick_quota_line();
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_fleet(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/fleet" || input == "/f" {
        render_fleet_radar();
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_bench(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let endpoint = &mut *c.endpoint;
    if input == "/bench" || input.starts_with("/bench ") {
        let target_key = input.strip_prefix("/bench").unwrap_or("").trim();
        let bench_ep = if target_key.is_empty() {
            endpoint.clone()
        } else {
            resolve_endpoint(target_key)
        };
        let mut spin = hud::LiveSpinner::start(&format!(
            "🏎️  {} ({})",
            tr_en(
                "Model hız ve araç çağrısı testi",
                "Benchmarking model speed & tool-calling"
            ),
            bench_ep.key
        ));
        let bench_msgs = vec![
            ChatMessage::system(
                "You are a fast coding benchmark probe. Call the `read` tool on `Cargo.toml` with start_line=1 and end_line=5.",
            ),
            ChatMessage::user("Read lines 1..5 of Cargo.toml using the read tool now."),
        ];
        let tools_schema = crate::tools::tool_definitions();
        let res = crate::router::stream_chat_completion(
            &bench_ep,
            &bench_msgs,
            &tools_schema,
            |_| {},
            |_| {},
        );
        spin.stop();
        match res {
            Ok(cr) => {
                let total_sec = (cr.elapsed_ms as f64 / 1000.0).max(0.001);
                let decode_ms = cr.elapsed_ms.saturating_sub(cr.ttft_ms).max(1);
                let decode_sec = decode_ms as f64 / 1000.0;
                let out_toks = if cr.usage.completion_tokens > 0 {
                    cr.usage.completion_tokens as f64
                } else {
                    let est_bytes = cr.message.content.as_ref().map(|s| s.len()).unwrap_or(0)
                        + cr.message
                            .reasoning_content
                            .as_ref()
                            .map(|s| s.len())
                            .unwrap_or(0)
                        + cr.message
                            .tool_calls
                            .as_ref()
                            .map(|tcs| {
                                tcs.iter()
                                    .map(|t| t.function.name.len() + t.function.arguments.len())
                                    .sum()
                            })
                            .unwrap_or(0);
                    (est_bytes.div_ceil(4)).max(1) as f64
                };
                let tok_per_sec = out_toks / decode_sec;
                let tool_ok = cr
                    .message
                    .tool_calls
                    .as_ref()
                    .map(|tcs| {
                        tcs.iter().any(|tc| {
                            tc.function.name == "read"
                                && serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                                    .is_ok()
                        })
                    })
                    .unwrap_or(false);
                let tool_badge = if tool_ok {
                    format!("{}✅ PASS (read JSON){}", GREEN, RESET)
                } else {
                    format!("{}⚠️  NO TOOL CALL{}", YELLOW, RESET)
                };
                println!(
                    "\n{}╭─ 🏎️  SPAVN MODEL BENCHMARK [{}] ──────────────────────────────{}",
                    CYAN, bench_ep.key, RESET
                );
                println!(
                    "{}│{}  • Model       : {}{}{}",
                    CYAN, RESET, BOLD, bench_ep.label, RESET
                );
                println!(
                    "{}│{}  • TTFT        : {}{} ms{} {}",
                    CYAN,
                    RESET,
                    CYAN,
                    cr.ttft_ms,
                    RESET,
                    tr_en("(VRAM yükleme + prefill)", "(VRAM load + prefill)")
                );
                println!(
                    "{}│{}  • Speed (Decode): {}{:.1} tok/s{} ({:.2}s production / {:.2}s total)",
                    CYAN, RESET, GREEN, tok_per_sec, RESET, decode_sec, total_sec
                );
                println!("{}│{}  • Tool-Call   : {}", CYAN, RESET, tool_badge);
                println!(
                    "{}╰──────────────────────────────────────────────────────────────────{}",
                    CYAN, RESET
                );
            }
            Err(e) => {
                println!(
                    "\n{}✗ Benchmark error ({}): {}{}",
                    RED, bench_ep.key, e, RESET
                );
            }
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_copy(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/copy" || input.starts_with("/copy ") {
        let arg = input.strip_prefix("/copy").unwrap_or("").trim();
        let regions = crate::hud::copy_regions();
        if regions.is_empty() {
            println!(
                "\n{}📋{}{}",
                DIM,
                tr_en(
                    " Bu oturumda henüz kopyalanacak çıktı yok — önce bir görev çalıştırın, ardından /copy ile alanları listeleyin",
                    " No output to copy in this session yet — run a task first, then use /copy to list regions",
                ),
                RESET
            );
            return Some(SlashOutcome::Handled);
        }
        let print_menu = |regions: &[crate::hud::CopyRegion]| {
            println!(
                "\n{}╭─ 📋 {} ────────────────────────────────{}",
                CYAN,
                tr_en("KOPYALANABİLİR ALANLAR", "COPYABLE REGIONS"),
                RESET
            );
            for (idx, r) in regions.iter().enumerate() {
                let flat: String = r
                    .body
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ⏎ ");
                let chars: Vec<char> = flat.chars().collect();
                let preview: String = if chars.len() > 52 {
                    chars[..52].iter().collect::<String>() + "…"
                } else {
                    flat
                };
                println!(
                    "{}│{}  {} → {}{}",
                    CYAN,
                    RESET,
                    idx + 1,
                    r.label,
                    if preview.is_empty() {
                        String::new()
                    } else {
                        format!(" {}· \"{}\"{}", DIM, preview.replace('"', "'"), RESET)
                    },
                );
            }
            println!(
                "{}╰─ {}{}",
                CYAN,
                tr_en("Kullanım: /copy <numara>", "Usage: /copy <number>"),
                RESET
            );
        };
        if arg.is_empty() {
            // Interactive pick: arrow keys + free-text filter, mirroring /role and @skills
            // menus. Non-TTY callers fall back to the printed numbered list.
            let items: Vec<MenuItem> = regions
                .iter()
                .enumerate()
                .map(|(idx, r)| {
                    let flat: String = r
                        .body
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ⏎ ");
                    let chars: Vec<char> = flat.chars().collect();
                    let preview: String = if chars.len() > 52 {
                        chars[..52].iter().collect::<String>() + "…"
                    } else {
                        flat
                    };
                    MenuItem {
                        key: (idx + 1).to_string(),
                        badge: format!("{}{}{}", CYAN, r.label, RESET),
                        desc: preview.replace('"', "'"),
                    }
                })
                .collect();
            if let Some(chosen) = select_interactive_menu(
                tr_en(
                    "📋 KOPYALANABİLİR ALAN | yaz: arama · ↑↓: seç · ↵: kopyala · Esc: iptal",
                    "📋 COPYABLE REGION | type: search · ↑↓: pick · ↵: copy · Esc: cancel",
                ),
                &items,
                0,
            ) {
                if let Ok(n) = chosen.parse::<usize>() {
                    if n >= 1 && n <= regions.len() {
                        match crate::clipboard::copy_to_clipboard(&regions[n - 1].body) {
                            Ok(()) => println!(
                                "\n{}📋 {}{}{}",
                                GREEN,
                                regions[n - 1].label,
                                tr_en(" → panoya kopyalandı", " → copied to clipboard"),
                                RESET
                            ),
                            Err(e) => println!(
                                "\n{}📋 {}: {}{}",
                                RED,
                                tr_en("kopyalama başarısız", "copy failed"),
                                e,
                                RESET
                            ),
                        }
                    }
                }
            }
            return Some(SlashOutcome::Handled);
        }
        match arg.parse::<usize>() {
            Ok(n) if n >= 1 && n <= regions.len() => {
                match crate::clipboard::copy_to_clipboard(&regions[n - 1].body) {
                    Ok(()) => println!(
                        "\n{}📋 {}{}{}",
                        GREEN,
                        regions[n - 1].label,
                        tr_en(" → panoya kopyalandı", " → copied to clipboard"),
                        RESET
                    ),
                    Err(e) => println!(
                        "\n{}📋 {}: {}{}",
                        RED,
                        tr_en("kopyalama başarısız", "copy failed"),
                        e,
                        RESET
                    ),
                }
            }
            Ok(n) => {
                println!(
                    "\n{}✗ {} {}{}",
                    RED,
                    tr_en("numara aralık dışı:", "number out of range:"),
                    n,
                    RESET
                );
                print_menu(&regions);
            }
            Err(_) if arg.is_empty() => print_menu(&regions),
            Err(_) => {
                println!(
                    "\n{}✗ {}: /copy 1..{}{}",
                    RED,
                    tr_en("geçersiz numara", "invalid number"),
                    regions.len(),
                    RESET
                );
                print_menu(&regions);
            }
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_diff(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/diff" || input == "/d" || input.starts_with("/diff ") {
        let path_filter = input.strip_prefix("/diff").unwrap_or("").trim();
        let mut cmd = std::process::Command::new("git");
        cmd.args(["diff", "--color=always"]);
        if !path_filter.is_empty() {
            cmd.arg("--").arg(path_filter);
        }
        match cmd.output() {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                if text.trim().is_empty() {
                    println!(
                        "\n{}{}{}",
                        GREEN,
                        tr_en(
                            "Çalışma ağacında kaydedilmemiş değişiklik yok.",
                            "Working tree clean. No uncommitted diffs."
                        ),
                        RESET
                    );
                } else {
                    println!(
                        "\n{}╭─ 🔍 GIT DIFF ──────────────────────────────────────────{}",
                        CYAN, RESET
                    );
                    let total_lines = text.lines().count();
                    for line in text.lines().take(120) {
                        println!("{}│{} {}", CYAN, RESET, line);
                    }
                    if total_lines > 120 {
                        println!(
                            "{}╰─ ... {} {}{}",
                            CYAN,
                            total_lines - 120,
                            tr_en(
                                "satır daha var (/diff <dosya>: filtre)",
                                "more lines (/diff <path>: filter)"
                            ),
                            RESET
                        );
                    } else {
                        println!(
                            "{}╰────────────────────────────────────────────────────────{}",
                            CYAN, RESET
                        );
                    }
                }
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                println!("\n{}✗ Git diff error: {}{}", RED, err.trim(), RESET);
            }
            Err(e) => println!("\n{}✗ Git command failed: {}{}", RED, e, RESET),
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_commit(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/commit" || input == "/cm" || input.starts_with("/commit ") {
        let custom_msg = input
            .strip_prefix("/commit")
            .or_else(|| input.strip_prefix("/cm"))
            .unwrap_or("")
            .trim()
            .to_string();

        let stat_out = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .unwrap_or_default();

        if stat_out.trim().is_empty() {
            println!(
                "\n{}{}{}",
                GREEN,
                tr_en(
                    "Commit edilecek bir değişiklik yok.",
                    "Nothing to commit, working tree clean."
                ),
                RESET
            );
            return Some(SlashOutcome::Handled);
        }

        let changed_files: Vec<String> = stat_out
            .lines()
            .filter_map(|l| l.get(3..))
            .map(|f| f.trim().to_string())
            .filter(|f| !f.is_empty())
            .collect();

        let msg = if !custom_msg.is_empty() {
            custom_msg
        } else {
            suggest_commit_message(&changed_files)
        };

        println!(
            "\n{}╭─ 📦 {} ────────────────────────────────────{}",
            CYAN,
            tr_en("GIT COMMIT", "GIT COMMIT"),
            RESET
        );
        println!(
            "{}│{}  {}{}{} ({} {})",
            CYAN,
            RESET,
            BOLD,
            tr_en("Değişen Dosyalar", "Changed Files"),
            RESET,
            changed_files.len(),
            tr_en("dosya", "files")
        );
        for f in changed_files.iter().take(8) {
            println!("{}│{}    • {}", CYAN, RESET, f);
        }
        println!(
            "{}│{}  {}{}{} \"{}{}{}\"",
            CYAN,
            RESET,
            BOLD,
            tr_en("Mesaj", "Message"),
            RESET,
            GREEN,
            msg,
            RESET
        );
        print!(
            "{}╰─ {} {}",
            CYAN,
            tr_en(
                "Onaylıyor musunuz? [e = Evet / H = Hayır]",
                "Approve? [y = Yes / N = No]"
            ),
            RESET
        );
        let _ = std::io::Write::flush(&mut std::io::stdout());

        let mut ans = String::new();
        // Ok(0) = EOF: never treat closed stdin as approval.
        if !matches!(std::io::stdin().read_line(&mut ans), Ok(n) if n > 0) {
            println!("\n{}✗ Commit iptal edildi.{}\n", YELLOW, RESET);
            return Some(SlashOutcome::Handled);
        }
        let clean = ans.trim().to_lowercase();
        if !matches!(clean.as_str(), "e" | "evet" | "y" | "yes") {
            println!("{}✗ Commit cancelled.{}\n", YELLOW, RESET);
            return Some(SlashOutcome::Handled);
        }

        let add_ok = std::process::Command::new("git")
            .args(["add", "-A"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !add_ok {
            println!("{}✗ git add failed.{}\n", RED, RESET);
            return Some(SlashOutcome::Handled);
        }

        match std::process::Command::new("git")
            .args(["commit", "-m", &msg])
            .output()
        {
            Ok(out) if out.status.success() => println!(
                "{}✓ {}{}\n",
                GREEN,
                tr_en("Commit başarıyla oluşturuldu.", "Committed successfully."),
                RESET
            ),
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                println!("{}✗ Commit failed: {}{}\n", RED, err.trim(), RESET);
            }
            Err(e) => println!("{}✗ Git error: {}{}\n", RED, e, RESET),
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_undo(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let ctx = &mut *c.ctx;
    if input == "/undo" || input == "/u" {
        match ctx.pop_undo() {
            Some(msg) => println!("\n{}{}{}", GREEN, msg, RESET),
            None => println!("\n{}No file change to undo.{}", YELLOW, RESET),
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_todo(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/todo"
        || input == "/tasks"
        || input.starts_with("/todo ")
        || input.starts_with("/tasks ")
    {
        let arg = input
            .strip_prefix("/todo")
            .or_else(|| input.strip_prefix("/tasks"))
            .unwrap_or("")
            .trim();
        if matches!(arg, "clear" | "c" | "temizle" | "reset") {
            crate::clear_live_tasks();
            println!(
                "\n{}✓ {}{}",
                GREEN,
                tr_en("Canlı görev listesi temizlendi.", "Live task list cleared."),
                RESET
            );
            return Some(SlashOutcome::Handled);
        }
        if let Some(rest) = arg
            .strip_prefix("done")
            .or_else(|| arg.strip_prefix("check"))
            .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let report = |idx: usize| {
                if crate::toggle_live_task(idx) {
                    println!(
                        "\n{}✓ #{}: {}{}",
                        GREEN,
                        idx,
                        tr_en("durumu güncellendi.", "status toggled."),
                        RESET
                    );
                } else {
                    println!(
                        "\n{}#{}: {}{}",
                        YELLOW,
                        idx,
                        tr_en("geçerli bir görev numarası değil.", "invalid task number."),
                        RESET
                    );
                }
            };
            match rest.trim().parse::<usize>() {
                Ok(idx) => report(idx),
                Err(_) => match hud::interactive_select_live_task() {
                    Some(idx) => report(idx),
                    None if crate::list_live_tasks().is_empty() => println!(
                        "\n{}📋 {}{}",
                        DIM,
                        tr_en(
                            "Aktif görev yok. Eklemek için `/todo <görev>` yazın.",
                            "No active tasks. Run `/todo <task>` to add one."
                        ),
                        RESET
                    ),
                    None => println!(
                        "\n{}📋 {}{}",
                        DIM,
                        tr_en(
                            "Seçim yapılmadı. Numarayla kapatmak için `/todo done <n>`.",
                            "Nothing selected. Close by number with `/todo done <n>`."
                        ),
                        RESET
                    ),
                },
            }
            return Some(SlashOutcome::Handled);
        }
        if let Some(rest) = arg.strip_prefix("add ") {
            crate::add_live_task(rest.trim().to_string());
        } else if !arg.is_empty() && !matches!(arg, "list" | "ls") {
            crate::add_live_task(arg.to_string());
        }
        let items = crate::list_live_tasks();
        if items.is_empty() {
            println!(
                "\n{}📋 {}{}",
                DIM,
                tr_en(
                    "Aktif görev yok. Eklemek için `/todo <görev>` yazın veya 2+ adımlı bir iş başlatın.",
                    "No active tasks. Run `/todo <task>` or start a multi-step task."
                ),
                RESET
            );
        } else {
            let done_cnt = items
                .iter()
                .filter(|t| t.status == crate::LiveTaskStatus::Done)
                .count();
            println!(
                "\n{}╭─ 📋 {} [{}/{}] (/todo done ← ↑↓ · /todo clear){}",
                CYAN,
                tr_en("Canlı Görev Takibi", "Live Task Tracker"),
                done_cnt,
                items.len(),
                RESET
            );
            for (i, item) in items.iter().enumerate() {
                let (icon, color) = match item.status {
                    crate::LiveTaskStatus::Done => ("✓", GREEN),
                    crate::LiveTaskStatus::InProgress => ("▶", YELLOW),
                    crate::LiveTaskStatus::Pending => ("○", DIM),
                };
                println!(
                    "{}│{}  {}#{:<2} {} {}{}",
                    CYAN,
                    RESET,
                    color,
                    i + 1,
                    icon,
                    item.title,
                    RESET
                );
            }
            println!(
                "{}╰──────────────────────────────────────────────────────────────{}",
                CYAN, RESET
            );
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_think(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let show_thinking = &mut *c.show_thinking;
    if input == "/think" {
        *show_thinking = !*show_thinking;
        println!(
            "\n{}💭 Thinking Flow: {}{}",
            DIM,
            if *show_thinking {
                tr_en("AÇIK", "ENABLED")
            } else {
                tr_en("KAPALI", "DISABLED")
            },
            RESET
        );
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_recap(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let messages = &mut *c.messages;
    if input == "/recap" || input.starts_with("/recap ") {
        let arg = input.strip_prefix("/recap").unwrap_or("").trim();
        if matches!(arg, "toggle" | "off" | "on") {
            let enabled = match arg {
                "on" => set_idle_recap(true),
                "off" => set_idle_recap(false),
                _ => toggle_idle_recap(),
            };
            println!(
                "\n{}※ {}: {}{}{}",
                MAGENTA,
                tr_en(
                    "Otomatik Boşta Kalma Özeti (Idle Recap)",
                    "Automatic Idle Recap"
                ),
                BOLD,
                if enabled {
                    tr_en(
                        "AÇIK (6s boşta kalınca gösterilir)",
                        "ENABLED (shown after 6s idle)",
                    )
                } else {
                    tr_en("KAPALI", "DISABLED")
                },
                RESET
            );
        } else {
            let cols = term_size().1;
            if let Some(line) = build_session_recap_line(messages, cols) {
                println!("\n{}", line);
            } else {
                let enabled = hud::is_idle_recap_enabled();
                println!(
                    "\n{}※ {}: {}{}{}",
                    MAGENTA,
                    tr_en(
                        "Henüz özetlenecek tur yok · Idle Recap",
                        "No turns yet · Idle Recap"
                    ),
                    BOLD,
                    if enabled {
                        tr_en("AÇIK", "ENABLED")
                    } else {
                        tr_en("KAPALI", "DISABLED")
                    },
                    RESET
                );
            }
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_compact(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let endpoint = &mut *c.endpoint;
    let session_file = &mut *c.session_file;
    let messages = &mut *c.messages;
    if input == "/compact" || input == "/c" {
        perform_manual_compact(endpoint, messages, None);
        rewrite_session(session_file, messages);
        crate::memory::invalidate_system_prompt_cache();
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_compact_focus(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let endpoint = &mut *c.endpoint;
    let session_file = &mut *c.session_file;
    let messages = &mut *c.messages;
    if let Some(focus) = input
        .strip_prefix("/compact ")
        .or_else(|| input.strip_prefix("/c "))
    {
        perform_manual_compact(endpoint, messages, Some(focus.trim()));
        rewrite_session(session_file, messages);
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_resume(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let session_file = &mut *c.session_file;
    let session_name = &mut *c.session_name;
    let messages = &mut *c.messages;
    if input == "/resume" || input == "/sessions" {
        if let Some(chosen_path) = interactive_select_session(session_file) {
            let loaded = load_session(&chosen_path);
            if !loaded.is_empty() {
                *session_file = chosen_path;
                *session_name = session_file
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                *messages = loaded;
                if let Some(key) = load_session_model(session_file) {
                    if key != endpoint.key {
                        *endpoint = resolve_endpoint(&key);
                    }
                }
                crate::clear_live_tasks();
                crate::clear_queued_messages();
                crate::session_title::reset_session_title();
                hud::clear_window_topic();
                let topic = messages
                    .iter()
                    .rev()
                    .find(|m| m.role == "user")
                    .and_then(|m| m.content.as_deref())
                    .unwrap_or("");
                hud::set_window_topic(topic);
                refresh_system_prompt(cwd, endpoint, session_file, messages);
                render_session_resume_preview(session_file, messages);
            }
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_new(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let ctx = &mut *c.ctx;
    let session_file = &mut *c.session_file;
    let session_name = &mut *c.session_name;
    let messages = &mut *c.messages;
    if input == "/new" || input == "/n" {
        crate::clear_live_tasks();
        crate::clear_queued_messages();
        crate::session_title::reset_session_title();
        hud::clear_window_topic();
        *session_file = new_session_path();
        *session_name = session_file
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let sys = ChatMessage::system(cached_system_prompt(cwd, endpoint.wants_compact_prompt()));
        append_message(session_file, &sys);
        save_session_model(session_file, &endpoint.key);
        *messages = vec![sys];
        setup_scroll_region();
        render_welcome_header(endpoint, ctx.access, &ctx.default_host, cwd, session_name);
        println!(
            "\n{}✨ Fresh clean session started: {}{}{}",
            GREEN, BOLD, session_name, RESET
        );
        return Some(SlashOutcome::Handled);
    }
    None
}

fn collect_user_turn_indices(messages: &[ChatMessage]) -> Vec<usize> {
    messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "user")
        .map(|(i, _)| i)
        .collect()
}

fn slice_messages_through_user_turn(
    messages: &[ChatMessage],
    turn_1based: usize,
) -> Option<Vec<ChatMessage>> {
    let user_idxs = collect_user_turn_indices(messages);
    if turn_1based == 0 || turn_1based > user_idxs.len() {
        return None;
    }
    let cutoff = if turn_1based < user_idxs.len() {
        user_idxs[turn_1based]
    } else {
        messages.len()
    };
    Some(messages[..cutoff].to_vec())
}

fn cmd_fork(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let endpoint = &mut *c.endpoint;
    let session_file = &mut *c.session_file;
    let session_name = &mut *c.session_name;
    let messages = &mut *c.messages;
    let trimmed = input.trim();
    if trimmed == "/tree" || trimmed == "/fork list" {
        let user_idxs = collect_user_turn_indices(messages);
        if user_idxs.is_empty() {
            println!("\n{}🌿 No user turns in this session yet.{}", DIM, RESET);
            return Some(SlashOutcome::Handled);
        }
        println!(
            "\n{}🌿 Session Turn Tree ({} turns — use `/fork <N>` to branch from turn N):{}",
            GREEN,
            user_idxs.len(),
            RESET
        );
        for (turn_no, &msg_idx) in user_idxs.iter().enumerate() {
            let raw = messages[msg_idx].content.as_deref().unwrap_or("");
            let clean = crate::session::strip_spavn_internal_blocks(raw);
            let preview: String = clean
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(80)
                .collect();
            println!(
                "  {}#{} {}[msg {}]{} {}",
                BOLD,
                turn_no + 1,
                DIM,
                msg_idx,
                RESET,
                preview
            );
        }
        return Some(SlashOutcome::Handled);
    }
    if trimmed == "/fork" {
        *session_file = fork_session(messages);
        save_session_model(session_file, &endpoint.key);
        *session_name = session_file
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        println!(
            "\n{}🌿 Current session cloned and branched to a new file: {}{}{} ({} messages kept)",
            GREEN,
            BOLD,
            session_name,
            RESET,
            messages.len()
        );
        return Some(SlashOutcome::Handled);
    }
    if let Some(arg) = trimmed.strip_prefix("/fork ") {
        let arg = arg.trim().trim_start_matches('#');
        if let Ok(turn_n) = arg.parse::<usize>() {
            if let Some(sliced) = slice_messages_through_user_turn(messages, turn_n) {
                *messages = sliced;
                *session_file = fork_session(messages);
                save_session_model(session_file, &endpoint.key);
                *session_name = session_file
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                println!(
                    "\n{}🌿 Branched from turn #{} into {}{}{} ({} messages kept; original session untouched)",
                    GREEN,
                    turn_n,
                    BOLD,
                    session_name,
                    RESET,
                    messages.len()
                );
                return Some(SlashOutcome::Handled);
            } else {
                let total = collect_user_turn_indices(messages).len();
                println!(
                    "\n{}⚠️  Turn #{} out of range (session has {} user turns; run `/tree` to list).{}",
                    YELLOW, turn_n, total, RESET
                );
                return Some(SlashOutcome::Handled);
            }
        }
    }
    None
}

fn cmd_role_shortcuts(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let active_role = &mut *c.active_role;
    if let Some(rest) = input
        .strip_prefix("/refactor ")
        .or_else(|| input.strip_prefix("/review "))
        .or_else(|| input.strip_prefix("/security "))
        .or_else(|| input.strip_prefix("/test "))
        .or_else(|| input.strip_prefix("/docs "))
    {
        let cmd_head = input.split_whitespace().next().unwrap_or("");
        if let Some(r) = AgentRoleKey::parse_alias(cmd_head.trim_start_matches('/')) {
            *active_role = r;
            push_queued_message(rest.trim().to_string());
            return Some(SlashOutcome::Handled);
        }
    }
    None
}

fn cmd_role(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let active_role = &mut *c.active_role;
    if input == "/role" {
        if let Some(chosen_role) = interactive_select_role(*active_role) {
            *active_role = chosen_role;
            println!(
                "\n{}🎭 {}: {}{}{} {}{}",
                GREEN,
                tr_en("Aktif Spavn Uzmanlık Rolü", "Active Spavn Specialist Role"),
                BOLD,
                active_role.badge(),
                RESET,
                DIM,
                tr_en(
                    "(Hedef görevi aşağıya yazın veya 'devam et' diyerek başlatın)",
                    "(Type your target task below or type 'continue' to start)"
                ),
            );
            print!("{}", RESET);
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_role_set(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let active_role = &mut *c.active_role;
    if let Some(rest) = input.strip_prefix("/role ") {
        let mut parts = rest.trim().splitn(2, ' ');
        let role_tok = parts.next().unwrap_or("");
        let inline_prompt = parts.next().map(str::trim).filter(|s| !s.is_empty());
        if let Some(r) = AgentRoleKey::parse_alias(role_tok) {
            *active_role = r;
            println!(
                "\n{}🎭 {}: {}{}{}",
                GREEN,
                tr_en("Aktif Spavn Uzmanlık Rolü", "Active Spavn Specialist Role"),
                BOLD,
                active_role.badge(),
                RESET
            );
            if let Some(p) = inline_prompt {
                push_queued_message(p.to_string());
            }
        } else {
            println!(
                "{}{}{}",
                YELLOW,
        tr_en(
                    "Kullanım: /role <auto|coder|reviewer|security|test|docs|refactor> [isteğe bağlı görev]",
                    "Usage: /role <auto|coder|reviewer|security|test|docs|refactor> [optional task]"
                ),
                RESET
            );
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_janitor(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    if input == "/janitor" || input == "/j" {
        render_janitor_panel(cwd);
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_audit(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/audit" {
        render_audit_panel(None);
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_audit_file(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if let Some(file_flt) = input
        .strip_prefix("/blame ")
        .or_else(|| input.strip_prefix("/audit "))
    {
        render_audit_panel(Some(file_flt.trim()));
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_blame_panel(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/blame" {
        render_audit_panel(None);
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_wiki(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    if input == "/wiki" || input == "/w" {
        render_repo_wiki(cwd);
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_pins(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    if input == "/pin" || input == "/pins" || input == "/p" {
        render_pins_panel(cwd);
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_pin_add(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let messages = &mut *c.messages;
    if let Some(note) = input.strip_prefix("/pin ") {
        let pin = add_pin(cwd, note);
        if !messages.is_empty() {
            messages[0] =
                ChatMessage::system(cached_system_prompt(cwd, endpoint.wants_compact_prompt()));
        }
        println!(
            "\n{}📌 Pinned to project context (#{}): {}{}{}",
            GREEN, pin.id, BOLD, pin.content, RESET
        );
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_unpin(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let messages = &mut *c.messages;
    if let Some(id_str) = input.strip_prefix("/unpin ") {
        if let Ok(id) = id_str.trim().parse::<usize>() {
            if remove_pin(cwd, id) {
                if !messages.is_empty() {
                    messages[0] = ChatMessage::system(cached_system_prompt(
                        cwd,
                        endpoint.wants_compact_prompt(),
                    ));
                }
                println!("\n{}🗑️  Pinned note deleted: #{}{}", GREEN, id, RESET);
            } else {
                println!("\n{}Pin not found: #{}{}", YELLOW, id, RESET);
            }
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_goals(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    if input == "/goal" || input == "/goals" || input == "/g" {
        render_goals_panel(cwd);
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_goal_done(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let messages = &mut *c.messages;
    if let Some(id_str) = input.strip_prefix("/goal done ") {
        if let Ok(id) = id_str.trim().parse::<usize>() {
            if complete_goal(id) {
                if !messages.is_empty() {
                    messages[0] = ChatMessage::system(cached_system_prompt(
                        cwd,
                        endpoint.wants_compact_prompt(),
                    ));
                }
                println!("\n{}✅ Target marked as completed: #{}{}", GREEN, id, RESET);
            } else {
                println!("\n{}Target not found: #{}{}", YELLOW, id, RESET);
            }
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_goal_add(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let messages = &mut *c.messages;
    if let Some(obj) = input.strip_prefix("/goal ") {
        let g = add_goal(cwd, obj);
        if !messages.is_empty() {
            messages[0] =
                ChatMessage::system(cached_system_prompt(cwd, endpoint.wants_compact_prompt()));
        }
        println!(
            "\n{}🎯 Yeni proje hedefi eklendi (#{}): {}{}{}",
            GREEN, g.id, BOLD, g.objective, RESET
        );
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_clear(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let ctx = &mut *c.ctx;
    let session_file = &mut *c.session_file;
    let session_name = &mut *c.session_name;
    let messages = &mut *c.messages;
    if input == "/clear" {
        crate::clear_live_tasks();
        crate::clear_queued_messages();
        crate::session_title::reset_session_title();
        hud::clear_window_topic();
        crate::memory::invalidate_system_prompt_cache();
        let sys = ChatMessage::system(cached_system_prompt(cwd, endpoint.wants_compact_prompt()));
        *messages = vec![sys];
        rewrite_session(session_file, messages);
        setup_scroll_region();
        render_welcome_header(endpoint, ctx.access, &ctx.default_host, cwd, session_name);
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_jobs(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/jobs"
        || input == "/ps"
        || input.starts_with("/jobs ")
        || input.starts_with("/ps ")
    {
        let rest = input
            .strip_prefix("/jobs")
            .or_else(|| input.strip_prefix("/ps"))
            .unwrap_or("")
            .trim();
        let out = crate::tools::handle_bg_job_slash(rest);
        println!("\n{}{}{}", CYAN, out, RESET);
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_update(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let endpoint = &mut *c.endpoint;
    let ctx = &mut *c.ctx;
    let active_phase = &mut *c.active_phase;
    let session_file = &mut *c.session_file;
    if input == "/update" || input == "/upgrade" || input == "/upd" {
        if crate::update::is_check_disabled() {
            println!(
                "\n{}⚠️  {}{}",
                YELLOW,
                tr_en(
                    "Sürüm denetimi kapalı (`updateCheck: false` veya SPAVN_UPDATE_CHECK).",
                    "Update check is off (`updateCheck: false` or SPAVN_UPDATE_CHECK)."
                ),
                RESET
            );
            return Some(SlashOutcome::Handled);
        }

        // In-place upgrade: ask the release endpoint what is newest (this also refreshes
        // the cache the banner reads), and when a native prebuilt asset exists for this platform,
        // download it, replace the installed binary on a fresh inode, verify it execs, then re-exec
        // into it — no manual command. Falls back to status/advice for cargo/brew/custom installs.
        match crate::update::check_now() {
            Ok(Some(info)) => {
                if crate::update::is_externally_managed() {
                    render_update_notice(&info);
                    return Some(SlashOutcome::Handled);
                }
                let bin_src = match crate::update::fetch_verified_asset_binary() {
                    Ok(path) => path,
                    Err(crate::update::AssetError::Unavailable) => {
                        render_update_notice(&info);
                        return Some(SlashOutcome::Handled);
                    }
                    Err(crate::update::AssetError::ChecksumMismatch(reason)) => {
                        eprintln!("\n{}✗ {}{}", RED, reason, RESET);
                        return Some(SlashOutcome::Handled);
                    }
                };
                let home_bin = crate::update::install_target_binary();
                println!(
                    "\n{}⬇️  v{} → v{} ...{}",
                    GREEN, info.current, info.latest, RESET
                );
                let staged_ok = home_bin.parent().map(|p| p.exists()).unwrap_or(false)
                    && stage_binary(&bin_src, &home_bin)
                    && probe_binary(&home_bin);
                let _ = std::fs::remove_file(&bin_src);
                if staged_ok {
                    link_alias(&home_bin);
                    let access_str = match ctx.access {
                        AccessMode::Safe => "safe",
                        AccessMode::Auto => "auto",
                        AccessMode::Sovereign => "sovereign",
                    };
                    let session_path_str = session_file.to_string_lossy().to_string();
                    let reload_args = [
                        "-s",
                        &session_path_str,
                        "-m",
                        &endpoint.key,
                        "-a",
                        access_str,
                        "-P",
                        active_phase.as_str(),
                        "--host",
                        &ctx.default_host,
                    ];
                    println!(
                        "\n{}🔄 [SPAVN Update]: v{} installed, restarting...{}",
                        GREEN, info.latest, RESET
                    );
                    reset_scroll_region();
                    #[cfg(unix)]
                    {
                        let _ = std::process::Command::new(&home_bin)
                            .args(reload_args)
                            .exec();
                    }
                    #[cfg(not(unix))]
                    {
                        if let Ok(mut child) = std::process::Command::new(&home_bin)
                            .args(reload_args)
                            .spawn()
                        {
                            let _ = child.wait();
                            std::process::exit(0);
                        }
                    }
                } else {
                    eprintln!(
                        "{}⚠️ {} {}{}",
                        YELLOW,
                        home_bin.display(),
                        tr_en(
                            "çalıştırılamıyor, mevcut sürümle devam ediliyor.",
                            "cannot exec, continuing on the current version."
                        ),
                        RESET
                    );
                }
                return Some(SlashOutcome::Handled);
            }
            Ok(None) => println!(
                "\n{}✅ SPAVN v{} is up to date.{} ({}/{})",
                GREEN,
                env!("CARGO_PKG_VERSION"),
                RESET,
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
            Err(e) => println!("\n{}⚠️  Version check failed: {}{}", YELLOW, e, RESET),
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_help(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/help" {
        println!(
            "\n{}╭─ ⚡ SPAVN v{} COMMANDS, BYOK & ENGINE FEATURES ───────────────────────{}",
            CYAN,
            env!("CARGO_PKG_VERSION"),
            RESET
        );
        println!(
            "{}│{}  {}/ (veya /menu){}                Interactive arrow-key main command menu",
            CYAN, RESET, BOLD, RESET
        );
        println!("{}│{}  {}/model (/m) · /local{}          Two-column Provider (←/→) & Model (↑/↓) picker (this session only)", CYAN, RESET, BOLD, RESET);
        println!("{}│{}  {}/model default · /default{}     Pin the active model as the default for new sessions", CYAN, RESET, BOLD, RESET);
        println!("{}│{}  {}/bench [model]{}                TTFT, tok/s and Tool-Call test on active/specified model", CYAN, RESET, BOLD, RESET);
        println!("{}│{}  {}/byok (/b){}                    BYOK API Key & Custom Provider (Base URL) manager", CYAN, RESET, BOLD, RESET);
        println!("{}│{}  {}/login · /provider (/connect){} Direct provider login (CLI Auth, Browser or Local Server)", CYAN, RESET, BOLD, RESET);
        println!("{}│{}  {}/queue (/qlist){}               Message queue editing & live steer (Steer/Queue) mode", CYAN, RESET, BOLD, RESET);
        println!("{}│{}  {}/resume (-r) · /new · /fork{}   Session history picker, new session and branching", CYAN, RESET, BOLD, RESET);
        println!("{}│{}  {}/recap (/recap toggle){}        Last-step summary of the session (※ recap:) and 6s idle recap", CYAN, RESET, BOLD, RESET);
        println!("{}│{}  {}/role{}                         Spavn specialist role (Auto/Coder/Reviewer/Security/Test/Docs/Refactor)", CYAN, RESET, BOLD, RESET);
        println!("{}│{}  {}/plan · /code · \\{}             Faz: 📐 PLAN (salt-okunur) ↔ 💻 CODE (uygulama)", CYAN, RESET, BOLD, RESET);
        println!("{}│{}  {}/janitor (/j){}                 Run Spavn Janitor quality gates (check/types/lint/test)", CYAN, RESET, BOLD, RESET);
        println!("{}│{}  {}/audit · /blame <dosya>{}       HMAC-linked AI action and file-change audit trail", CYAN, RESET, BOLD, RESET);
        println!(
            "{}│{}  {}/diff [/yol] · /commit [mesaj]{} Git changes and approved smart commit",
            CYAN, RESET, BOLD, RESET
        );
        println!(
            "{}│{}  {}/copy [N] · /jobs (/ps){}        Copy output region to clipboard · Background jobs",
            CYAN, RESET, BOLD, RESET
        );
        println!("{}│{}  {}/wiki (/w){}                    Live project module & architecture map (Repo Wiki)", CYAN, RESET, BOLD, RESET);
        println!(
            "{}│{}  {}/pin <not> · /unpin <id>{}      Pin a permanent architectural rule to the project context",
            CYAN, RESET, BOLD, RESET
        );
        println!(
            "{}│{}  {}/goal <hedef> · /goal done N{}  Save and track project goals",
            CYAN, RESET, BOLD, RESET
        );
        println!(
            "{}│{}  {}/update (/upgrade){}            Verify and install the newest release (or show channel command)",
            CYAN, RESET, BOLD, RESET
        );
        println!("{}│{}  {}Shift+Tab · Esc · Ctrl+R{}      Change permission · Cancel action/menu · Live reload", CYAN, RESET, BOLD, RESET);
        println!(
            "{}╰────────────────────────────────────────────────────────────────────────────{}",
            CYAN, RESET
        );
        return Some(SlashOutcome::Handled);
    }
    None
}

pub fn dispatch_slash_command(input: &str, c: &mut SlashCtx<'_>) -> SlashOutcome {
    for handler in SLASH_HANDLERS {
        if let Some(outcome) = handler(c, input) {
            return outcome;
        }
    }
    SlashOutcome::NotSlash
}

/// Heuristic Conventional-Commit message derived from the changed file list.
fn suggest_commit_message(changed_files: &[String]) -> String {
    let first = changed_files
        .first()
        .map(|s| s.as_str())
        .unwrap_or("project");
    if changed_files.iter().any(|f| f.contains("test")) {
        format!("test: update test suites ({})", first)
    } else if changed_files.iter().all(|f| f.ends_with(".md")) {
        "docs: update documentation and project rules".to_string()
    } else if changed_files
        .iter()
        .any(|f| f.contains("hud") || f.contains("ui"))
    {
        format!(
            "feat(hud): refine dock layout and visual elements ({})",
            first
        )
    } else if changed_files
        .iter()
        .any(|f| f.contains("tool") || f.contains("guard"))
    {
        format!("fix(tools): harden file and system execution ({})", first)
    } else {
        format!("feat: update {}", first)
    }
}

#[cfg(test)]
mod slash_tests {
    use super::*;
    use std::path::PathBuf;

    fn dummy_endpoint() -> ModelEndpoint {
        ModelEndpoint {
            key: "test".to_string(),
            model: "test-model".to_string(),
            base_url: "http://127.0.0.1:8000/v1".to_string(),
            api_key: String::new(),
            label: "test".to_string(),
            is_local_flag: true,
            has_quota_pool: false,
            configured_context_window: None,
        }
    }

    fn run_cmd(
        input: &str,
        ctx: &mut ToolContext,
        phase: &mut AgentPhase,
        role: &mut AgentRoleKey,
        thinking: &mut bool,
    ) -> SlashOutcome {
        let mut ep = dummy_endpoint();
        let mut quota = String::new();
        let mut prefill = None;
        let mut sess_file = PathBuf::from("/tmp/spavn-slash-test.jsonl");
        let mut sess_name = "test".to_string();
        let mut msgs = Vec::new();
        dispatch_slash_command(
            input,
            &mut SlashCtx {
                cwd: "/tmp",
                endpoint: &mut ep,
                ctx,
                active_phase: phase,
                active_role: role,
                show_thinking: thinking,
                quota_badge: &mut quota,
                prefill_input: &mut prefill,
                session_file: &mut sess_file,
                session_name: &mut sess_name,
                messages: &mut msgs,
            },
        )
    }

    #[cfg(unix)]
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spavn-stage-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn probe_binary_rejects_a_path_that_cannot_exec() {
        let dir = scratch("probe");
        // A script, not `/bin/sh`: the probe appends `--version`, and `dash --version` (Ubuntu's
        // `/bin/sh`) exits 2, so `/bin/sh` is not a portable "this execs" control.
        let ok = dir.join("ok.sh");
        std::fs::write(&ok, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&ok, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert!(probe_binary(&ok), "a script that exits 0 must probe ok");

        let failing = dir.join("failing.sh");
        std::fs::write(&failing, "#!/bin/sh\nexit 3\n").unwrap();
        std::fs::set_permissions(
            &failing,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        assert!(
            !probe_binary(&failing),
            "a non-zero exit must fail the probe"
        );

        let junk = dir.join("spavn");
        std::fs::write(&junk, "not a binary").unwrap();
        std::fs::set_permissions(&junk, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .unwrap();
        assert!(!probe_binary(&junk), "a non-executable file must fail");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The failure this whole path exists for: on Apple Silicon an arm64 binary with no valid
    /// signature is SIGKILLed by `amfid` before `main()`, so the shell only reports `[1] killed`
    /// (137). A probe that returns true for that binary would exec the session into a kill.
    #[cfg(target_os = "macos")]
    #[test]
    fn probe_binary_rejects_a_binary_whose_signature_is_gone() {
        // The probe must see a binary that answers `--version`, so use the real release artifact
        // rather than the test harness (which treats `--version` as a filter and exits non-zero).
        let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/spavn");
        let codesign = Path::new("/usr/bin/codesign");
        if !real.exists() || !codesign.exists() {
            return;
        }
        let dir = scratch("unsigned");
        let victim = dir.join("spavn");
        if std::fs::copy(&real, &victim).is_err() {
            return;
        }
        assert!(probe_binary(&victim), "the copy must run while signed");
        let removed = std::process::Command::new(codesign)
            .arg("--remove-signature")
            .arg(&victim)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if !removed.map(|s| s.success()).unwrap_or(false) {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        assert!(
            !probe_binary(&victim),
            "an unsigned binary is killed on exec and must never be exec'd into"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn stage_binary_leaves_a_runnable_binary_on_a_fresh_inode() {
        let dir = scratch("stage");
        // A shell script, not a Mach-O: `codesign -s - -f` rewrites the signature of a Mach-O and
        // changes its size, which would make the byte comparison below test layout, not staging.
        let src = dir.join("src.sh");
        std::fs::write(&src, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&src, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();

        let dest = dir.join("spavn");
        std::fs::write(&dest, "stale").unwrap();
        let before = std::fs::metadata(&dest).unwrap().ino();

        assert!(stage_binary(&src, &dest), "staging should succeed");
        assert_ne!(
            std::fs::metadata(&dest).unwrap().ino(),
            before,
            "rename must replace the inode, not overwrite it"
        );
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            std::fs::read(&src).unwrap(),
            "the staged file must be a full copy of the source"
        );
        assert!(probe_binary(&dest), "the staged file must still exec");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn link_alias_replaces_a_stale_copy_with_a_symlink() {
        let dir = scratch("alias");
        let bin = dir.join("spavn");
        std::fs::write(&bin, "x").unwrap();
        let alias = dir.join("spvn");
        std::fs::write(&alias, "stale copy").unwrap();
        // `None`: the real `~/bin` must stay out of a test run.
        link_alias_in(&bin, None);
        let meta = std::fs::symlink_metadata(&alias).unwrap();
        assert!(meta.file_type().is_symlink(), "spvn must become a symlink");
        assert_eq!(std::fs::read_link(&alias).unwrap(), bin);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn link_alias_repoints_only_existing_entries_in_the_given_user_bin() {
        let dir = scratch("alias-userbin");
        let bin = dir.join("spavn");
        std::fs::write(&bin, "x").unwrap();
        let user_bin = dir.join("userbin");
        std::fs::create_dir_all(&user_bin).unwrap();
        std::fs::write(user_bin.join("spavn"), "stale copy").unwrap();
        link_alias_in(&bin, Some(&user_bin));
        assert_eq!(std::fs::read_link(user_bin.join("spavn")).unwrap(), bin);
        assert!(
            user_bin.join("spvn").symlink_metadata().is_err(),
            "an entry that was not there must not be created"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn non_slash_input_returns_not_slash() {
        let mut ctx = ToolContext::new(
            AccessMode::Safe,
            "local".to_string(),
            PathBuf::from("/tmp"),
            AgentPhase::Code,
        );
        let mut phase = AgentPhase::Code;
        let mut role = AgentRoleKey::Auto;
        let mut thinking = true;
        assert!(matches!(
            run_cmd(
                "hello world",
                &mut ctx,
                &mut phase,
                &mut role,
                &mut thinking
            ),
            SlashOutcome::NotSlash
        ));
        assert!(matches!(
            run_cmd(
                "/unknown_command_xyz",
                &mut ctx,
                &mut phase,
                &mut role,
                &mut thinking
            ),
            SlashOutcome::NotSlash
        ));
    }

    #[test]
    fn plan_and_code_commands_toggle_phase_and_sync_ctx() {
        let mut ctx = ToolContext::new(
            AccessMode::Safe,
            "local".to_string(),
            PathBuf::from("/tmp"),
            AgentPhase::Code,
        );
        let mut phase = AgentPhase::Code;
        let mut role = AgentRoleKey::Auto;
        let mut thinking = true;

        assert!(matches!(
            run_cmd("/plan", &mut ctx, &mut phase, &mut role, &mut thinking),
            SlashOutcome::Handled
        ));
        assert_eq!(phase, AgentPhase::Plan);
        assert_eq!(ctx.phase, AgentPhase::Plan);

        assert!(matches!(
            run_cmd("/code", &mut ctx, &mut phase, &mut role, &mut thinking),
            SlashOutcome::Handled
        ));
        assert_eq!(phase, AgentPhase::Code);
        assert_eq!(ctx.phase, AgentPhase::Code);
    }

    #[test]
    fn access_command_updates_context_mode() {
        let mut ctx = ToolContext::new(
            AccessMode::Safe,
            "local".to_string(),
            PathBuf::from("/tmp"),
            AgentPhase::Code,
        );
        let mut phase = AgentPhase::Code;
        let mut role = AgentRoleKey::Auto;
        let mut thinking = true;

        assert!(matches!(
            run_cmd(
                "/access auto",
                &mut ctx,
                &mut phase,
                &mut role,
                &mut thinking
            ),
            SlashOutcome::Handled
        ));
        assert_eq!(ctx.access, AccessMode::Auto);

        assert!(matches!(
            run_cmd(
                "/access sovereign",
                &mut ctx,
                &mut phase,
                &mut role,
                &mut thinking
            ),
            SlashOutcome::Handled
        ));
        assert_eq!(ctx.access, AccessMode::Sovereign);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(local: bool) -> ModelEndpoint {
        ModelEndpoint {
            key: "k".into(),
            model: "m".into(),
            base_url: "http://x/v1".into(),
            api_key: "k".into(),
            label: "l".into(),
            is_local_flag: local,
            has_quota_pool: false,
            configured_context_window: None,
        }
    }

    #[test]
    fn model_switch_rebuilds_system_prompt_for_locality() {
        let path = std::env::temp_dir().join(format!("spavn-refresh-{}.jsonl", std::process::id()));
        let mut msgs = vec![ChatMessage::system("old"), ChatMessage::user("hi")];
        refresh_system_prompt(".", &ep(true), &path, &mut msgs);
        let compact = msgs[0].content.clone().unwrap();
        assert!(compact.contains("# Rules") && !compact.contains("Engineering Constitution"));
        refresh_system_prompt(".", &ep(false), &path, &mut msgs);
        assert!(msgs[0]
            .content
            .as_ref()
            .unwrap()
            .contains("Engineering Constitution"));
        assert_eq!(msgs.len(), 2);
        let _ = std::fs::remove_file(path);
    }
}
