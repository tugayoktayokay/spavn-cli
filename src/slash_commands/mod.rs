/// Route slash command `println!` output through `hud::emit_line` so Full-Screen TUI mode
/// captures every command report cleanly into the viewport without scrolling raw stdout.
macro_rules! println {
    () => {
        crate::hud::emit_line("")
    };
    ($($arg:tt)*) => {
        crate::hud::emit_line(&format!($($arg)*))
    };
}

mod dev_cmds;
mod session_cmds;

use dev_cmds::*;
use session_cmds::*;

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

/// Code-signing identifier of every installed `spavn` binary on macOS. Without `-i` an ad-hoc
/// signature takes the staging file name (`.spavn.tmp.<pid>`), so every update looked like a
/// different program to macOS privacy records; a fixed identifier keeps one identity across
/// updates.
pub const SIGNING_IDENTIFIER: &str = "dev.spavn.cli";

/// Copies `src` onto a fresh inode beside `dest`, ad-hoc signs it on macOS under
/// [`SIGNING_IDENTIFIER`], then renames it into place. Writing over the inode `dest` already
/// points at leaves a stale code signature in the kernel cache, and the next `execve()` of that
/// path is killed before `main()` runs.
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
        for (cmd, args) in [
            ("codesign", &["-s", "-", "-f", "-i", SIGNING_IDENTIFIER][..]),
            ("xattr", &["-c"][..]),
        ] {
            let _ = std::process::Command::new(cmd)
                .args(args)
                .arg(&tmp)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    #[cfg(windows)]
    {
        // Windows forbids overwriting a running `.exe` directly, but allows renaming it out of
        // the way first (`spavn.exe` -> `spavn.exe.old`) and moving the fresh binary into place.
        let backup = parent.join(format!("{}.old", name));
        let _ = std::fs::remove_file(&backup);
        let moved_old = dest.exists() && std::fs::rename(dest, &backup).is_ok();
        if std::fs::rename(&tmp, dest).is_err() {
            if moved_old {
                let _ = std::fs::rename(&backup, dest);
            }
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        true
    }
    #[cfg(not(windows))]
    {
        if std::fs::rename(&tmp, dest).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        true
    }
}

/// Points `spvn` at `spavn` as a symlink, matching `install.sh`, and also keeps
/// `~/bin/spavn` and `~/bin/spvn` symlinked to the canonical `~/.local/bin/spavn` binary
/// if `~/bin` exists on `PATH`, preventing stale copies with invalidated macOS kernel vnode signatures.
pub(crate) fn link_alias(binary: &Path) {
    let user_bin = crate::config::home_dir().join("bin");
    link_alias_in(binary, Some(&user_bin));
}

/// [`link_alias`] with the `~/bin` directory passed in. Tests hand over their own directory (or
/// `None`), so a test run can never repoint the entries in the real `~/bin`.
fn link_alias_in(binary: &Path, user_bin: Option<&Path>) {
    let Some(parent) = binary.parent() else {
        return;
    };
    #[cfg(windows)]
    let alias = parent.join("spvn.exe");
    #[cfg(not(windows))]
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
    cmd_profile,
    cmd_secrets,
    cmd_tools,
    cmd_rules,
    cmd_checks,
    cmd_extensions,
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
    cmd_extension,
];

fn cmd_extension(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if !input.starts_with('/') {
        return None;
    }
    let body = input.trim_start_matches('/');
    let mut parts = body.splitn(2, char::is_whitespace);
    let name = parts.next()?.trim();
    if name.is_empty() {
        return None;
    }
    let args = parts.next().unwrap_or("").trim();
    let cwd = c.cwd;
    let out = crate::hooks::run_extension_command(Path::new(cwd), name, args)?;
    println!("{}", out);
    Some(SlashOutcome::Handled)
}

fn cmd_rules(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cmd = input.trim();
    if cmd == "/rules" || cmd == "/kurallar" {
        let profile = crate::profile::ProjectProfile::load(std::path::Path::new(c.cwd));
        println!("\n{}\n", profile.rules_report());
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_checks(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cmd = input.trim();
    if cmd == "/checks" || cmd == "/kontroller" {
        let profile = crate::profile::ProjectProfile::load(std::path::Path::new(c.cwd));
        println!("\n{}\n", profile.checks_report());
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_extensions(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cmd = input.trim();
    if cmd == "/extensions" || cmd == "/eklentiler" {
        let profile = crate::profile::ProjectProfile::load(std::path::Path::new(c.cwd));
        println!("\n{}\n", profile.extensions_report());
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_tools(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input.trim() == "/tools" || input.trim() == "/araçlar" {
        let registry = crate::tools::registry::ToolRegistry::load(std::path::Path::new(c.cwd));
        println!("\n{}\n", registry.summary());
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_profile(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input.trim() == "/profile" || input.trim() == "/profil" {
        let profile = crate::profile::ProjectProfile::load(std::path::Path::new(c.cwd));
        println!("\n{}\n", profile.summary());
        return Some(SlashOutcome::Handled);
    }
    None
}

fn cmd_secrets(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let trimmed = input.trim();
    let rest = trimmed
        .strip_prefix("/secrets")
        .or_else(|| trimmed.strip_prefix("/sırlar"))
        .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))?;
    let rest = rest.trim();
    if rest.is_empty() || rest == "list" {
        let items = crate::secrets::list_secrets();
        if items.is_empty() {
            println!(
                "\n{}Secrets vault is empty.{} Use `/secrets env <VAR>` or `/secrets set <NAME> <VALUE>`.\n",
                DIM, RESET
            );
        } else {
            println!("\n{}Registered secrets (values hidden):{}", BOLD, RESET);
            for (id, name, len) in items {
                let label = name.unwrap_or_else(|| "(unnamed)".to_string());
                println!(
                    "  {}• $$SEC{}$${}  {} ({} chars)",
                    CYAN, id, RESET, label, len
                );
            }
            println!();
        }
        return Some(SlashOutcome::Handled);
    }
    if let Some(var) = rest.strip_prefix("env ").map(str::trim) {
        match crate::secrets::register_from_env(var) {
            Ok(ph) => println!("\n{}✓ Registered `{}` as {}{}\n", GREEN, var, ph, RESET),
            Err(e) => println!("\n{}✗ {}{}\n", RED, e, RESET),
        }
        return Some(SlashOutcome::Handled);
    }
    if let Some(set_rest) = rest.strip_prefix("set ").map(str::trim) {
        let mut parts = set_rest.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("").trim();
        let value = parts.next().unwrap_or("").trim();
        if name.is_empty() || value.is_empty() {
            println!("\n{}Usage: /secrets set <NAME> <VALUE>{}\n", YELLOW, RESET);
        } else {
            match crate::secrets::register_secret(Some(name), value) {
                Ok(ph) => println!("\n{}✓ Registered `{}` as {}{}\n", GREEN, name, ph, RESET),
                Err(e) => println!("\n{}✗ {}{}\n", RED, e, RESET),
            }
        }
        return Some(SlashOutcome::Handled);
    }
    if let Some(key) = rest
        .strip_prefix("rm ")
        .or_else(|| rest.strip_prefix("del "))
        .map(str::trim)
    {
        if crate::secrets::remove_secret(key) {
            println!("\n{}✓ Removed secret `{}`{}\n", GREEN, key, RESET);
        } else {
            println!("\n{}Secret `{}` not found.{}\n", YELLOW, key, RESET);
        }
        return Some(SlashOutcome::Handled);
    }
    println!(
        "\n{}Usage: /secrets [list | env <VAR> | set <NAME> <VALUE> | rm <ID|NAME>]{}\n",
        YELLOW, RESET
    );
    Some(SlashOutcome::Handled)
}

fn cmd_exit(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if matches!(
        input,
        "/exit" | "/quit" | "/x" | ":q" | ":wq" | "q!" | "exit" | "quit"
    ) {
        let cwd = c.cwd;
        let messages = &*c.messages;
        let _ = crate::memory::capture_decisions_from_messages(cwd, messages);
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
        crate::ext_worker::reset();
        if !messages.is_empty() {
            messages.retain(|m| {
                !(m.role == "assistant"
                    && m.tool_calls.is_none()
                    && m.content
                        .as_deref()
                        .map(|c| c.contains("DSML") && c.contains("invoke"))
                        .unwrap_or(false))
            });
            let sys_msg =
                ChatMessage::system(cached_system_prompt(cwd, endpoint.wants_compact_prompt()));
            if messages.first().is_some_and(|m| m.role == "system") {
                messages[0] = sys_msg;
            } else {
                messages.insert(0, sys_msg);
            }
            rewrite_session(session_file, messages);
        }
        reset_scroll_region();
        let skill_count = discover_skills().len();
        println!(
            "\n{}🔄 [SPAVN Live Reload]: Binary, system core and {} skills reloaded with session preserved...{}",
            GREEN, skill_count, RESET
        );
        let exe_path = {
            let home = crate::config::home_dir();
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
        crate::hud::leave_fullscreen();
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

fn cmd_update(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let endpoint = &mut *c.endpoint;
    let ctx = &mut *c.ctx;
    let active_phase = &mut *c.active_phase;
    let session_file = &mut *c.session_file;
    let trimmed = input.trim();
    let is_update_cmd = trimmed == "/update"
        || trimmed == "/upgrade"
        || trimmed == "/upd"
        || trimmed.starts_with("/update ")
        || trimmed.starts_with("/upgrade ")
        || trimmed.starts_with("/upd ");
    if is_update_cmd {
        let mut force = false;
        let mut check_only = false;
        for flag in trimmed.split_whitespace().skip(1) {
            match flag {
                "-f" | "--force" => force = true,
                "-c" | "--check" => check_only = true,
                _ => {}
            }
        }
        let emit_line = |msg: String| {
            if crate::hud::is_fullscreen_active() {
                crate::hud::push_notice(&msg);
                crate::hud::fullscreen::repaint_live_stream();
            } else {
                println!("\n{}", msg);
            }
        };

        if crate::update::is_check_disabled() && !force {
            emit_line(format!(
                "{}⚠️  {}{}",
                YELLOW,
                tr_en(
                    "Sürüm denetimi kapalı (`updateCheck: false` veya SPAVN_UPDATE_CHECK).",
                    "Update check is off (`updateCheck: false` or SPAVN_UPDATE_CHECK)."
                ),
                RESET
            ));
            return Some(SlashOutcome::Handled);
        }

        // In-place upgrade (OMP-parity): checks latest release + platform asset readiness,
        // downloads & SHA-256 verifies, stages on a fresh inode, verifies `--version`, and re-execs.
        match crate::update::check_now_opts(force) {
            Ok(Some(info)) => {
                if check_only {
                    emit_line(format!(
                        "{}↑ v{} → v{} ({}){}",
                        YELLOW,
                        info.current,
                        info.latest,
                        if info.asset_ready || crate::update::is_externally_managed() {
                            tr_en("hazır · /update ile kur", "ready · run /update")
                        } else {
                            tr_en(
                                "CI paketi henüz yüklenmedi",
                                "platform asset not uploaded yet",
                            )
                        },
                        RESET
                    ));
                    return Some(SlashOutcome::Handled);
                }
                if crate::update::is_externally_managed() {
                    render_update_notice(&info);
                    return Some(SlashOutcome::Handled);
                }
                if !info.asset_ready {
                    let target = crate::update::target_triple().unwrap_or(std::env::consts::ARCH);
                    emit_line(format!(
                        "{}⏳ v{} {} ({}). {}{}",
                        YELLOW,
                        info.latest,
                        tr_en(
                            "yayında ama bu platformun paketi henüz GitHub Release'e yüklenmedi",
                            "is tagged, but this platform's release asset is not uploaded yet",
                        ),
                        target,
                        tr_en(
                            "CI derlemesi sürüyor olabilir; birkaç dakika sonra tekrar /update deneyin.",
                            "CI build may still be running; retry /update in a few minutes.",
                        ),
                        RESET
                    ));
                    return Some(SlashOutcome::Handled);
                }
                emit_line(format!(
                    "{}⬇️  v{} → v{} {}...{}",
                    GREEN,
                    info.current,
                    info.latest,
                    tr_en("indiriliyor", "downloading"),
                    RESET
                ));
                let bin_src = match crate::update::fetch_verified_asset_binary() {
                    Ok(path) => path,
                    Err(crate::update::AssetError::Unavailable) => {
                        render_update_notice(&info);
                        return Some(SlashOutcome::Handled);
                    }
                    Err(crate::update::AssetError::ChecksumMismatch(reason)) => {
                        emit_line(format!("{}✗ {}{}", RED, reason, RESET));
                        return Some(SlashOutcome::Handled);
                    }
                };
                let home_bin = crate::update::install_target_binary();
                let staged_ok = home_bin.parent().map(|p| p.exists()).unwrap_or(false)
                    && stage_binary(&bin_src, &home_bin)
                    && probe_binary(&home_bin);
                let _ = std::fs::remove_file(&bin_src);
                if staged_ok {
                    link_alias(&home_bin);
                    crate::update::request_install_check();
                    let verified_ver = crate::update::verify_installed_version(&home_bin)
                        .unwrap_or_else(|| info.latest.clone());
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
                    if crate::hud::is_fullscreen_active() {
                        crate::hud::leave_fullscreen();
                    }
                    println!(
                        "\n{}🔄 [SPAVN Update]: v{} {}, {}...{}",
                        GREEN,
                        verified_ver,
                        tr_en("kuruldu", "installed"),
                        tr_en("yeniden başlatılıyor", "restarting"),
                        RESET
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
                    emit_line(format!(
                        "{}⚠️ {} {}{}",
                        YELLOW,
                        home_bin.display(),
                        tr_en(
                            "çalıştırılamıyor, mevcut sürümle devam ediliyor.",
                            "cannot exec, continuing on the current version."
                        ),
                        RESET
                    ));
                }
                return Some(SlashOutcome::Handled);
            }
            Ok(None) => {
                emit_line(format!(
                    "{}✅ SPAVN v{} {} ({}/{}){}",
                    GREEN,
                    env!("CARGO_PKG_VERSION"),
                    tr_en("güncel.", "is up to date."),
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    RESET
                ));
                if let Some(warning) = crate::update::other_installs_warning() {
                    emit_line(format!("{}{}{}", YELLOW, warning, RESET));
                }
            }
            Err(e) => emit_line(format!(
                "{}⚠️  {}: {}{}",
                YELLOW,
                tr_en("Sürüm kontrolü başarısız", "Version check failed"),
                e,
                RESET
            )),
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

fn save_theme(name: &str) -> Result<(), String> {
    crate::config::update_user_config(|cfg| cfg.theme = Some(name.to_string()))
}

fn theme_save_note(saved: Result<(), String>) -> String {
    saved
        .err()
        .map(|e| format!(" (kaydedilemedi: {e})"))
        .unwrap_or_default()
}

pub fn dispatch_slash_command(input: &str, c: &mut SlashCtx<'_>) -> SlashOutcome {
    let trimmed = input.trim();
    if trimmed == "/name" || trimmed.starts_with("/name ") {
        let arg = trimmed.strip_prefix("/name").unwrap_or("").trim();
        let msg = if arg.is_empty() {
            let cur = crate::config::agent_display_name();
            format!(
                "✨ {} ({})",
                crate::config::tr_en(
                    &format!("Aktif ajan ismi: {}", cur),
                    &format!("Active agent name: {}", cur),
                ),
                crate::config::tr_en(
                    "/name <isim> ile değiştir · /name reset ile sıfırla",
                    "/name <name> to rename · /name reset to restore default",
                )
            )
        } else if matches!(
            arg.to_ascii_lowercase().as_str(),
            "reset" | "default" | "clear" | "spavn"
        ) {
            let saved = crate::config::update_user_config(|cfg| cfg.agent_name = None);
            refresh_system_prompt(c.cwd, c.endpoint, c.session_file, c.messages);
            hud::fullscreen::invalidate_screen_diff();
            format!(
                "✨ {}{}",
                crate::config::tr_en(
                    "Ajan ismi varsayılana sıfırlandı: SPAVN",
                    "Agent name reset to default: SPAVN",
                ),
                theme_save_note(saved)
            )
        } else {
            let clean = crate::config::sanitize_agent_name(Some(arg));
            let saved = crate::config::update_user_config(|cfg| {
                cfg.agent_name = if clean == "SPAVN" {
                    None
                } else {
                    Some(clean.clone())
                };
            });
            refresh_system_prompt(c.cwd, c.endpoint, c.session_file, c.messages);
            hud::fullscreen::invalidate_screen_diff();
            format!(
                "✨ {}{}",
                crate::config::tr_en(
                    &format!("Ajan ismi güncellendi: {}", clean),
                    &format!("Agent name updated: {}", clean),
                ),
                theme_save_note(saved)
            )
        };
        if hud::is_fullscreen_active() {
            hud::push_notice(&msg);
        } else {
            println!("\n{}", msg);
        }
        return SlashOutcome::Handled;
    }
    if trimmed == "/theme" || trimmed.starts_with("/theme ") {
        let arg = trimmed.strip_prefix("/theme").unwrap_or("").trim();
        let msg = if arg.is_empty() {
            let next = hud::cycle_theme_variant();
            // Under `NO_COLOR` every choice resolves to minimal; do not make that permanent.
            let saved = if hud::theme().is_no_color() && next == "minimal" {
                Ok(())
            } else {
                save_theme(next)
            };
            hud::fullscreen::invalidate_screen_diff();
            format!(
                "🎨 Tema değiştirildi: {} (mevcut: {}){}",
                next,
                hud::ThemeVariant::all_names().join(", "),
                theme_save_note(saved)
            )
        } else {
            match hud::set_theme_variant(arg) {
                Ok(v) => {
                    hud::fullscreen::invalidate_screen_diff();
                    let saved = save_theme(&arg.to_ascii_lowercase());
                    format!("🎨 Aktif tema: {}{}", v.as_str(), theme_save_note(saved))
                }
                Err(e) => format!("✗ {}", e),
            }
        };
        if hud::is_fullscreen_active() {
            hud::push_notice(&msg);
        } else {
            println!("\n{}", msg);
        }
        return SlashOutcome::Handled;
    }
    if trimmed == "/tui" || trimmed.starts_with("/tui ") {
        let arg = trimmed
            .strip_prefix("/tui")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if let Some(m) = arg.strip_prefix("mouse") {
            let m = m.trim();
            let enable = match m {
                "on" | "1" | "true" => true,
                "off" | "0" | "false" => false,
                _ => !hud::fullscreen::wants_fullscreen_mouse(),
            };
            hud::fullscreen::set_fullscreen_mouse(enable);
            let msg = if enable {
                "◆ Fullscreen fare takibi açık (tekerlek + kaydırma çubuğu; Ghostty link: Shift+Cmd+Tık)."
            } else {
                "◆ Fullscreen fare takibi kapalı (Ghostty doğal Cmd+Tık link & metin seçimi; PgUp/Dn: kaydır)."
            };
            if hud::is_fullscreen_active() {
                hud::push_notice(msg);
            } else {
                println!("\n{}", msg);
            }
            return SlashOutcome::Handled;
        }
        let want_fs = match arg.as_str() {
            "fullscreen" | "full" | "app" | "on" => true,
            "inline" | "classic" | "off" => false,
            _ => !hud::is_fullscreen_active(),
        };
        if want_fs {
            hud::enter_fullscreen();
            hud::push_notice("◆ Full-Screen App TUI aktif (Ctrl+B: yan panel · PgUp/Dn: kaydır · /tui mouse off)");
        } else {
            hud::leave_fullscreen();
            println!("\n◆ Inline TUI moduna geçildi — Ghostty doğal Cmd+Tık ve metin seçimi aktif (/tui ile tam ekrana dönebilirsiniz).");
        }
        return SlashOutcome::Handled;
    }
    for handler in SLASH_HANDLERS {
        if let Some(outcome) = handler(c, input) {
            return outcome;
        }
    }
    SlashOutcome::NotSlash
}

#[cfg(test)]
mod slash_tests;
#[cfg(test)]
mod tests;
