mod turn;
use turn::*;

use spavn::config::{load_user_config, tr_en};
use spavn::hud;
use spavn::hud::{
    draw_bottom_dock, interactive_select_session, interactive_select_slash_command,
    read_bottom_dock_input, render_welcome_header, reset_scroll_region, setup_scroll_region,
    PromptEvent,
};
use spavn::memory::{cached_system_prompt, current_workdir};
use spavn::router::{
    is_known_model_key, prune_stale_provider_cache, resolve_endpoint, ChatMessage,
};
use spavn::session::{
    append_message, fork_session, latest_session_path, load_session, load_session_model,
    new_session_path, repair_interrupted_session, rewrite_session, save_session_model,
    sessions_dir,
};
use spavn::skills::expand_inline_skills;
use spavn::slash_commands::{dispatch_slash_command, SlashCtx, SlashOutcome};
use spavn::spavn_engine::{
    record_knowledge_artifact, retrieve_relevant_artifacts, AgentPhase, AgentRoleKey,
};
use spavn::state::{install_sigint_handler, push_queued_message, queued_message_count};
use spavn::tools::{AccessMode, ToolContext};
use std::path::PathBuf;

const CYAN: &str = "\x1b[36m";
const BOLD: &str = "\x1b[1m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";

struct PersistentToolShutdownGuard;
impl Drop for PersistentToolShutdownGuard {
    fn drop(&mut self) {
        spavn::tools::shutdown_persistent_tools();
    }
}

/// Consumes a `new_context` tool request after the current turn: archives the old session,
/// compacts it to a fresh handoff summary, rewrites the session file, and invalidates the
/// system-prompt cache. Mirrors OMP's turn-local NewContextTool signal.
fn apply_new_context_if_requested(
    ctx: &mut ToolContext,
    endpoint: &spavn::router::ModelEndpoint,
    messages: &mut Vec<ChatMessage>,
    session_file: &PathBuf,
) {
    if !ctx.new_context_requested {
        return;
    }
    ctx.new_context_requested = false;
    let _ = spavn::session::archive_session_before_compact(session_file);
    spavn::session::perform_manual_compact(endpoint, messages, None);
    rewrite_session(session_file, messages);
    spavn::memory::invalidate_system_prompt_cache();
}

/// Append one panic to `~/.spavn/logs/panic.log` before the process dies.
///
/// The default hook only prints to the terminal that owns stderr, so a session that aborts in a
/// detached tab, a bridge pipe or a sub-agent thread leaves no trace at all — which is exactly the
/// "the message just stopped" report. Never panics itself: a failure here must not mask the
/// original panic.
fn record_panic(info: &std::panic::PanicHookInfo<'_>) {
    use std::io::Write as _;
    let dir = spavn::config::home_dir().join(".spavn/logs");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let location = info
        .location()
        .map(|l| format!("{}:{}", l.file(), l.line()))
        .unwrap_or_else(|| "unknown".to_string());
    let payload = info
        .payload()
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| info.payload().downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "<non-string panic payload>".to_string());
    let thread = std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_string();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("panic.log"))
    {
        let _ = writeln!(
            f,
            "--- ts={stamp} pid={} thread={thread} at={location}\n{payload}",
            std::process::id()
        );
    }
}

fn main() {
    #[cfg(windows)]
    if let Some(code) = spavn::tools::win_sandbox::maybe_run_from_cli_args() {
        std::process::exit(code);
    }
    let _tool_shutdown_guard = PersistentToolShutdownGuard;
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        record_panic(info);
        spavn::tools::shutdown_persistent_tools();
        hud::leave_fullscreen();
        reset_scroll_region();
        hud::restore_window_title();
        default_hook(info);
    }));
    install_sigint_handler();
    let cfg = load_user_config();
    // Drop auto-discovered model buckets of providers that no longer exist in `config.json`
    // so a decommissioned proxy cannot keep offering dead models.
    let _ = prune_stale_provider_cache(&cfg);
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env_model = std::env::var("SPAVN_MODEL").ok();
    let mut model_explicit = env_model.is_some();
    // Priority: SPAVN_MODEL > model last selected in any terminal > pinned `/default`.
    // `last_model` is validated against the live catalog first: a model whose provider was
    // removed from `config.json` must not be forwarded to another endpoint verbatim, which
    // surfaced as a raw `Upstream HTTP 404` on every bare launch.
    let mut model_key = env_model
        .or_else(|| {
            let last = spavn::config::load_last_model()?;
            is_known_model_key(&cfg, &last).then_some(last)
        })
        .unwrap_or_else(|| cfg.default_model.clone());
    let mut access_mode = AccessMode::Auto;
    let mut default_host = "local".to_string();
    let mut resume_last = false;
    let mut resume_session_arg: Option<String> = None;
    let mut interactive_resume = false;
    let mut restore_session = false;
    let mut force_interactive = false;
    let mut show_thinking = true;
    let mut quiet = false;
    let mut json_output = false;
    let mut phase_opt: Option<AgentPhase> = None;
    let mut warn_cost_usd: Option<f64> = std::env::var("SPAVN_WARN_COST")
        .ok()
        .and_then(|v| v.parse::<f64>().ok());
    let mut sandbox_mode = std::env::var("SPAVN_SANDBOX")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false);
    let mut bridge_socket: Option<String> = None;
    let mut max_cost_usd: Option<f64> = std::env::var("SPAVN_MAX_COST")
        .ok()
        .and_then(|v| v.parse::<f64>().ok());
    let mut worktree_mode = false;
    let mut apply_patch = false;
    let mut prompt_parts: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-m" | "--model" => {
                if i + 1 < args.len() {
                    model_key = args[i + 1].clone();
                    model_explicit = true;
                    i += 2;
                    continue;
                }
            }
            "-a" | "--access" => {
                if i + 1 < args.len() {
                    if let Some(m) = AccessMode::parse_alias(&args[i + 1]) {
                        access_mode = m;
                    }
                    i += 2;
                    continue;
                }
            }
            "-P" | "--phase" => {
                if i + 1 < args.len() {
                    if let Some(ph) = AgentPhase::parse_alias(&args[i + 1]) {
                        phase_opt = Some(ph);
                    }
                    i += 2;
                    continue;
                }
            }
            "-H" | "--host" => {
                if i + 1 < args.len() {
                    default_host = args[i + 1].clone();
                    i += 2;
                    continue;
                }
            }
            "-s" | "--session" => {
                if i + 1 < args.len() {
                    resume_session_arg = Some(args[i + 1].clone());
                    resume_last = true;
                    i += 2;
                    continue;
                }
            }
            "-i" | "--interactive" => {
                force_interactive = true;
                i += 1;
                continue;
            }
            "-c" | "--continue" => {
                resume_last = true;
                i += 1;
                continue;
            }
            "-r" | "--resume" => {
                interactive_resume = true;
                i += 1;
                continue;
            }
            "--restore" => {
                restore_session = true;
                resume_last = true;
                if i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    resume_session_arg = Some(args[i + 1].clone());
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            "-p" | "--prompt" => {
                if i + 1 < args.len() {
                    prompt_parts.push(args[i + 1].clone());
                    i += 2;
                    continue;
                }
            }
            "-t" | "--think" => {
                show_thinking = !show_thinking;
                i += 1;
                continue;
            }
            "-q" | "--quiet" => {
                quiet = true;
                i += 1;
                continue;
            }
            "-j" | "--json" => {
                quiet = true;
                json_output = true;
                i += 1;
                continue;
            }
            "mcp" if i == 0 => {
                spavn::mcp_server::run();
                return;
            }
            "--worktree" => {
                worktree_mode = true;
                i += 1;
                continue;
            }
            "--apply" => {
                apply_patch = true;
                i += 1;
                continue;
            }
            "--sandbox" => {
                sandbox_mode = true;
                i += 1;
                continue;
            }
            "--bridge" => {
                if i + 1 < args.len() {
                    bridge_socket = Some(args[i + 1].clone());
                    i += 2;
                    continue;
                }
            }
            "--warn-cost" => {
                if i + 1 < args.len() {
                    warn_cost_usd = args[i + 1].parse::<f64>().ok();
                    i += 2;
                    continue;
                }
            }
            "--max-cost" => {
                if i + 1 < args.len() {
                    max_cost_usd = args[i + 1].parse::<f64>().ok();
                    i += 2;
                    continue;
                }
            }
            "-v" | "-V" | "--version" => {
                println!(
                    "spavn v{} ({}/{})",
                    env!("CARGO_PKG_VERSION"),
                    std::env::consts::OS,
                    std::env::consts::ARCH
                );
                return;
            }
            "update" | "upgrade" if i == 0 => {
                let mut force = false;
                let mut check_only = false;
                for flag in args.iter().skip(1) {
                    match flag.as_str() {
                        "-f" | "--force" => force = true,
                        "-c" | "--check" => check_only = true,
                        "-h" | "--help" => {
                            println!(
                                "Check for and install SPAVN updates\n\n\
                                 USAGE\n  $ spavn update [FLAGS]\n\n\
                                 FLAGS\n\
                                   -c, --check    Check for updates without installing\n\
                                   -f, --force    Force reinstall even if already up to date"
                            );
                            return;
                        }
                        _ => {}
                    }
                }
                spavn::config::set_lang_en(spavn::config::detect_os_lang_en());
                println!(
                    "{}: {}",
                    tr_en("Mevcut sürüm", "Current version"),
                    env!("CARGO_PKG_VERSION")
                );
                let outcome = spavn::update::upgrade_installed_binary_with_opts(force, check_only);
                spavn::config::set_lang_en(spavn::config::detect_os_lang_en());
                let warn_other_installs = matches!(
                    outcome,
                    spavn::update::UpgradeOutcome::UpToDate
                        | spavn::update::UpgradeOutcome::Staged { .. }
                );
                match outcome {
                    spavn::update::UpgradeOutcome::UpToDate => println!(
                        "spavn v{} {}",
                        env!("CARGO_PKG_VERSION"),
                        tr_en(
                            "güncel — daha yeni sürüm yok.",
                            "up to date — no newer release."
                        )
                    ),
                    spavn::update::UpgradeOutcome::Available(info) => {
                        println!(
                            "{}: {}",
                            tr_en("Yeni sürüm mevcut", "New version available"),
                            info.latest
                        );
                        if !info.asset_ready && !spavn::update::is_externally_managed() {
                            println!(
                                "{}",
                                tr_en(
                                    "Not: Bu platformun hazır paketi henüz GitHub Release'e yüklenmedi (CI derlemesi sürüyor olabilir).",
                                    "Note: Prebuilt binary for this platform is not uploaded yet (CI build may still be running)."
                                )
                            );
                        }
                    }
                    spavn::update::UpgradeOutcome::ManagedExternally(info) => {
                        println!(
                            "spavn v{} → v{} ({})",
                            info.current,
                            info.latest,
                            tr_en(
                                "paket yöneticisi kurulumu; güncellemek için çalıştırın:",
                                "package-manager install; upgrade with:"
                            )
                        );
                        println!("  {}", info.command);
                    }
                    spavn::update::UpgradeOutcome::NoAsset(latest) => {
                        println!(
                            "v{latest} {}. ({}/{})",
                            tr_en(
                                "yayında ama bu platform için hazır ikili henüz yüklenmedi (CI derlemesi sürüyor olabilir)",
                                "is out, but no prebuilt binary is uploaded for this platform yet (CI build may still be running)"
                            ),
                            std::env::consts::OS,
                            std::env::consts::ARCH,
                        );
                        println!(
                            "{}: {}",
                            tr_en("Kaynaktan/elle güncelle", "Update manually"),
                            spavn::update::manual_install_command(),
                        );
                    }
                    spavn::update::UpgradeOutcome::Staged { latest, bin } => println!(
                        "spavn v{} → v{latest} {}. {} — {}.",
                        env!("CARGO_PKG_VERSION"),
                        tr_en("kuruldu", "installed"),
                        bin.display(),
                        tr_en(
                            "yeni sürümü bir sonraki başlatışta kullan",
                            "the new version will be used on next start",
                        ),
                    ),
                    spavn::update::UpgradeOutcome::CheckError(e) => {
                        eprintln!("{}: {e}", tr_en("Güncelleme başarısız", "Update failed"));
                        std::process::exit(1);
                    }
                }
                if warn_other_installs {
                    if let Some(warning) = spavn::update::other_installs_warning() {
                        println!("{warning}");
                    }
                }
                return;
            }
            "-h" | "--help" => {
                println!(
                    "SPAVN v{} ({}/{}) — Native Rust Coding Agent & Harness\n\
                     Usage: spavn [options] [prompt...]\n\n\
                     Run without arguments to open the interactive TUI. A prompt is executed\n\
                     headless, then the TUI opens only when -i/--interactive is given.\n\n\
                     Options:\n\
                     \x20 -m, --model <key>           Select model (default: {})\n\
                     \x20 -a, --access <mode>         Access mode: safe | auto | sovereign\n\
                     \x20 -P, --phase <phase>         Agent phase: plan | code\n\
                     \x20 -H, --host <host>           Default target host (default: local)\n\
                     \x20 -s, --session <id|fork:id>  Resume or fork a specific session\n\
                     \x20 -c, --continue              Continue latest session\n\
                     \x20 -r, --resume                Interactive session picker\n\
                     \x20 --restore [id]              Recover interrupted session & finish pending turn\n\
                     \x20 -i, --interactive           Start interactive TUI after initial prompt\n\
                     \x20 -p, --prompt <text>         Explicit prompt (same as a positional argument)\n\
                     \x20 -t, --think                 Toggle thinking stream display\n\
                     \x20 -q, --quiet                 Quiet/headless output mode\n\
                    \x20 -j, --json                  Structured JSON output mode\n\
                    \x20 --warn-cost <usd>           Warn once when estimated session spend reaches USD\n\
                    \x20 --sandbox                   Run bash/scripts in OS sandbox with API keys scrubbed\n\
                    \x20 --bridge <unix-socket>      Run headless desktop bridge over Unix socket\n\
                    \x20 --max-cost <usd>            Stop model requests once session spend reaches USD\n\
                    \x20 --worktree                  Headless: work in an isolated git worktree, report the patch\n\
                    \x20 --apply                     With --worktree: apply the patch to the repo on success\n\
                    \x20 mcp                         Run as a stdio MCP server (tool: spavn_run)\n\
                     \x20 -V, --version               Print version and exit\n\
                     \x20 -h, --help                  Print this help message\n\n\
                     Examples:\n\
                     \x20 spavn                                  Open the interactive TUI\n\
                     \x20 spavn \"explain src/router.rs\"           One headless turn, then exit\n\
                     \x20 spavn -a safe -m local \"fix the tests\"  Explicit mode, model, prompt\n\
                     \x20 spavn -c                               Continue the latest session\n\
                     \x20 spavn -s fork:session-17938104.jsonl    Fork a session and keep history\n\
                     \x20 spavn update                           Verify and install the latest release\n\n\
                     Paths:\n\
                     \x20 config    ~/.spavn/config.json      (override the root with SPAVN_HOME)\n\
                     \x20 sessions  ~/.spavn/sessions/         resumable JSONL, mode 0600\n\
                     \x20 audit     ~/.spavn/audit/            HMAC-chained action ledger\n\n\
                     Environment:\n\
                     \x20 SPAVN_MODEL, SPAVN_HOME, SPAVN_LANG, SPAVN_SHELL\n\
                     \x20 SPAVN_UPDATE_CHECK=0 disables the release check\n\
                     \x20 SPAVN_LOCAL_MODELS_URL, SPAVN_LOCAL_BASE_URL, SPAVN_FORCE_ANTHROPIC\n\
                     \x20 OPENAI_API_KEY, ANTHROPIC_API_KEY, GEMINI_API_KEY, OPENROUTER_API_KEY,\n\
                     \x20 DEEPSEEK_API_KEY, GROQ_API_KEY, XAI_API_KEY, SPAVN_API_KEY, SPAVN_BASE_URL\n\n\
                     Files:\n\
                     \x20 ~/.spavn/PROFILE.md               user profile injected into the prompt\n\
                     \x20 ~/.spavn/skills/                  on-demand domain instructions\n\
                     \x20 ~/.spavn/tool-output/             spilled tool output, kept 7 days (256 MB cap)\n\
                     \x20 ~/.spavn/audit.key                HMAC key for the audit chain\n\n\
                     Inside the TUI: /help lists every slash command, / lists the menu.\n\
                     /update checks for a newer release and upgrades in place (or prints the channel command).\n\
                     Docs: https://github.com/tugayoktayokay/spavn-cli#readme",
                    env!("CARGO_PKG_VERSION"),
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    cfg.default_model
                );
                return;
            }
            _ => {
                prompt_parts.push(args[i].clone());
            }
        }
        i += 1;
    }
    spavn::state::set_cost_limits(warn_cost_usd, max_cost_usd);

    let mut wt_guard: Option<spavn::tools::subagent::WorktreeGuard> = None;
    if worktree_mode {
        if prompt_parts.is_empty() || force_interactive {
            eprintln!("--worktree requires a headless prompt (-p) without -i");
            std::process::exit(2);
        }
        match spavn::tools::subagent::setup_cli_worktree(std::path::Path::new(&current_workdir())) {
            Ok((guard, sub)) => {
                if let Err(e) = std::env::set_current_dir(&sub) {
                    eprintln!("worktree chdir failed: {e}");
                    std::process::exit(2);
                }
                wt_guard = Some(guard);
            }
            Err(e) => {
                eprintln!("--worktree: {e}");
                std::process::exit(2);
            }
        }
    }
    let cwd = current_workdir();
    let mut endpoint = resolve_endpoint(&model_key);
    let mut active_phase = phase_opt.unwrap_or(AgentPhase::Code);
    let mut ctx = ToolContext::new(access_mode, default_host, PathBuf::from(&cwd), active_phase);
    ctx.sandbox = sandbox_mode;

    let resolve_session_target = |raw_spec: &str| -> Option<(PathBuf, Vec<ChatMessage>)> {
        let (do_fork, spec) = match raw_spec.strip_prefix("fork:") {
            Some(rest) => (true, rest.trim()),
            None => (false, raw_spec.trim()),
        };
        let target_path = if spec.is_empty() || spec.eq_ignore_ascii_case("latest") {
            latest_session_path()?
        } else {
            let direct = PathBuf::from(spec);
            if direct.exists() {
                direct
            } else {
                let in_dir = sessions_dir().join(spec);
                if in_dir.exists() {
                    in_dir
                } else {
                    let with_ext = sessions_dir().join(format!("{}.jsonl", spec));
                    if with_ext.exists() {
                        with_ext
                    } else {
                        return None;
                    }
                }
            }
        };
        let loaded = load_session(&target_path);
        if loaded.is_empty() {
            return None;
        }
        if do_fork {
            let forked = fork_session(&loaded);
            Some((forked, loaded))
        } else {
            Some((target_path, loaded))
        }
    };

    let (mut session_file, mut messages) = if let Some(ref spec) = resume_session_arg {
        if let Some(pair) = resolve_session_target(spec) {
            pair
        } else {
            let p = new_session_path();
            let sys =
                ChatMessage::system(cached_system_prompt(&cwd, endpoint.wants_compact_prompt()));
            append_message(&p, &sys);
            (p, vec![sys])
        }
    } else if resume_last {
        if let Some(path) = latest_session_path() {
            let loaded = load_session(&path);
            if !loaded.is_empty() {
                (path, loaded)
            } else {
                let p = new_session_path();
                let sys = ChatMessage::system(cached_system_prompt(
                    &cwd,
                    endpoint.wants_compact_prompt(),
                ));
                append_message(&p, &sys);
                (p, vec![sys])
            }
        } else {
            let p = new_session_path();
            let sys =
                ChatMessage::system(cached_system_prompt(&cwd, endpoint.wants_compact_prompt()));
            append_message(&p, &sys);
            (p, vec![sys])
        }
    } else {
        let p = new_session_path();
        let sys = ChatMessage::system(cached_system_prompt(&cwd, endpoint.wants_compact_prompt()));
        append_message(&p, &sys);
        (p, vec![sys])
    };

    // A resumed session continues on the model it was last using; an explicit `-m` / `SPAVN_MODEL`
    // still wins. Either way the session remembers its model from here on.
    if !model_explicit {
        if let Some(key) = load_session_model(&session_file) {
            if key != endpoint.key {
                endpoint = resolve_endpoint(&key);
            }
        }
    }
    save_session_model(&session_file, &endpoint.key);
    ctx.session_path = Some(session_file.clone());

    if let Some(first) = messages.first_mut().filter(|m| m.role == "system") {
        *first = ChatMessage::system(cached_system_prompt(&cwd, endpoint.wants_compact_prompt()));
    }

    if !prompt_parts.is_empty() && force_interactive {
        push_queued_message(prompt_parts.join(" "));
        prompt_parts.clear();
    }

    let restore_report = repair_interrupted_session(&mut messages);
    if restore_report.orphaned_tool_calls_repaired > 0 {
        rewrite_session(&session_file, &messages);
        if !quiet {
            println!(
                "{}🩺 [SPAVN RESTORE] {} {}{}",
                YELLOW,
                restore_report.orphaned_tool_calls_repaired,
                tr_en(
                    "yarım kalan tool çağrısı onarıldı.",
                    "interrupted tool call(s) repaired."
                ),
                RESET
            );
        }
    }
    if restore_session && restore_report.has_unfinished_turn && prompt_parts.is_empty() {
        if !quiet {
            println!(
                "{}🔄 [SPAVN RESTORE] {}{}",
                CYAN,
                tr_en(
                    "Yarım kalan tur devam ettiriliyor...",
                    "Continuing unfinished turn..."
                ),
                RESET
            );
        }
        ctx.current_model = endpoint.key.clone();
        if let Err(err) = run_agent_turn(
            &endpoint,
            &mut ctx,
            &mut messages,
            &session_file,
            show_thinking,
            None,
            quiet,
        ) {
            eprintln!("{}✗ {}: {}{}", RED, tr_en("Hata", "Error"), err, RESET);
            std::process::exit(1);
        }
        if !force_interactive {
            return;
        }
    }
    #[cfg(not(unix))]
    if bridge_socket.is_some() {
        eprintln!("--bridge is only supported on Unix; ignoring.");
    }
    #[cfg(unix)]
    if let Some(sock) = &bridge_socket {
        run_bridge(sock, endpoint, ctx, messages, session_file);
        return;
    }
    if !prompt_parts.is_empty() {
        // Same condition as the TUI first-run wizard: without a key the request would go out with
        // the "local" placeholder and come back as an opaque provider 401.
        if endpoint.needs_api_key() {
            eprintln!(
                "{}",
                tr_en(
                    &format!(
                        "Hata: '{}' modeli için API anahtarı yok. `spavn` ile açıp /login (veya /byok) çalıştırın, sağlayıcının API anahtarı ortam değişkenini ayarlayın ya da config.json içinde local_base_url tanımlayıp yerel bir model seçin.",
                        endpoint.key
                    ),
                    &format!(
                        "Error: no API key for model '{}'. Run `spavn` and use /login (or /byok), set the provider's API key environment variable, or set local_base_url in config.json and pick a local model.",
                        endpoint.key
                    )
                )
            );
            std::process::exit(2);
        }
        if quiet {
            show_thinking = false;
        }
        let raw_text = prompt_parts.join(" ");
        if raw_text.trim() == "/compact" || raw_text.trim().starts_with("/compact ") {
            let focus = raw_text
                .trim()
                .strip_prefix("/compact")
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let _ = spavn::session::archive_session_before_compact(&session_file);
            spavn::session::perform_manual_compact(&endpoint, &mut messages, focus);
            spavn::session::rewrite_session(&session_file, &messages);
            spavn::memory::invalidate_system_prompt_cache();
            if json_output {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "ok",
                        "command": "/compact",
                        "session": session_file.to_string_lossy(),
                        "messages_count": messages.len(),
                    })
                );
            } else if !quiet {
                println!(
                    "Compacted {} messages into {}",
                    messages.len(),
                    session_file.display()
                );
            }
            return;
        }
        hud::set_window_topic(&raw_text);
        let (mut expanded_text, activated_skills) = expand_inline_skills(&raw_text);
        let optional_role: Option<AgentRoleKey> = None;
        ctx.current_model = endpoint.key.clone();
        ctx.current_prompt = raw_text.clone();
        if !endpoint.is_local() {
            let relevant_artifacts = retrieve_relevant_artifacts(&cwd, &raw_text, 2);
            if !relevant_artifacts.is_empty() {
                let mut art_block = String::from("<spavn_knowledge_artifacts>\n");
                for a in &relevant_artifacts {
                    let mut unique_files = Vec::new();
                    for f in &a.files {
                        if !unique_files.contains(f) {
                            unique_files.push(f.clone());
                        }
                    }
                    art_block.push_str(&format!(
                        "- [{}] ({}): {}\n",
                        a.ts,
                        unique_files.join(", "),
                        a.summary
                    ));
                }
                art_block.push_str("</spavn_knowledge_artifacts>\n\n");
                expanded_text = format!("{}{}", art_block, expanded_text);
            }
        }
        if !activated_skills.is_empty() && !quiet {
            println!(
                "{}🧩 {} @{}{}",
                GREEN,
                tr_en("Aktif Yetenek(ler) Yüklendi", "Active Skill(s) Loaded"),
                activated_skills.join(", @"),
                RESET
            );
        }
        if let Some(phase_preamble) = ctx.phase.preamble() {
            if let Some(r) = optional_role {
                if matches!(
                    r,
                    AgentRoleKey::Reviewer | AgentRoleKey::Security | AgentRoleKey::Docs
                ) {
                    expanded_text = format!("{}\n\n{}", r.preamble(), expanded_text);
                }
            }
            expanded_text = format!("{}\n\n{}", phase_preamble, expanded_text);
        } else if let Some(r) = optional_role {
            expanded_text = format!("{}\n\n{}", r.preamble(), expanded_text);
        }
        let user_msg = ChatMessage::user(expanded_text);
        append_message(&session_file, &user_msg);
        messages.push(user_msg);

        let undo_before = ctx.undo_stack.len();
        if let Err(err) = run_agent_turn(
            &endpoint,
            &mut ctx,
            &mut messages,
            &session_file,
            show_thinking,
            None,
            quiet,
        ) {
            if json_output {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "error",
                        "model": endpoint.key,
                        "session": session_file.to_string_lossy(),
                        "error": err,
                    })
                );
            } else if quiet {
                eprintln!("{}: {}", tr_en("Hata", "Error"), err);
            } else {
                eprintln!("{}✗ {}: {}{}", RED, tr_en("Hata", "Error"), err, RESET);
            }
            if let Some(g) = wt_guard.as_mut() {
                g.cleanup();
            }
            std::process::exit(1);
        }
        apply_new_context_if_requested(&mut ctx, &endpoint, &mut messages, &session_file);
        if ctx.undo_stack.len() > undo_before {
            let touched: Vec<String> = ctx.undo_stack[undo_before..]
                .iter()
                .map(|u| u.target.clone())
                .collect();
            let summary = spavn::spavn_engine::turn_work_summary(&messages, &raw_text);
            record_knowledge_artifact(&cwd, &touched, &summary);
        }
        let mut files_changed: Vec<String> = ctx.undo_stack[undo_before..]
            .iter()
            .map(|u| u.target.clone())
            .collect();
        if let Some(g) = wt_guard.as_ref() {
            // macOS reports temp paths both as /var/... and /private/var/...; strip either form.
            let mut roots = vec![g.worktree_path.to_string_lossy().to_string()];
            if let Ok(c) = std::fs::canonicalize(&g.worktree_path) {
                roots.push(c.to_string_lossy().to_string());
            }
            for f in files_changed.iter_mut() {
                if let Some(rest) = roots.iter().find_map(|r| f.strip_prefix(r.as_str())) {
                    *f = rest
                        .trim_start_matches(std::path::MAIN_SEPARATOR)
                        .to_string();
                }
            }
        }
        files_changed.sort();
        files_changed.dedup();
        let _ = spavn::memory::capture_decisions_from_messages(&cwd, &messages);
        let mut wt_report = serde_json::Value::Null;
        if let Some(g) = wt_guard.as_mut() {
            wt_report = spavn::tools::subagent::finish_cli_worktree(g, apply_patch);
            g.cleanup();
        }
        if json_output {
            let reply = messages
                .iter()
                .rev()
                .find(|m| m.role == "assistant")
                .and_then(|m| m.content.as_deref())
                .unwrap_or("")
                .trim_end();
            println!(
                "{}",
                serde_json::json!({
                    "status": "ok",
                    "model": endpoint.key,
                    "phase": ctx.phase.as_str(),
                    "session": session_file.to_string_lossy(),
                    "reply": reply,
                    "messages_count": messages.len(),
                    "files_changed": files_changed,
                    "cost_usd": spavn::state::session_cost_usd(),
                    "gate": spavn::harness::gate_stats_json(),
                    "worktree": wt_report,
                })
            );
        } else if quiet {
            if let Some(last) = messages.iter().rev().find(|m| m.role == "assistant") {
                if let Some(text) = last.content.as_deref() {
                    if !text.trim().is_empty() {
                        println!("{}", text.trim_end());
                    }
                }
            }
        }
        return;
    }

    let mut session_name = session_file
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let _fs_guard = hud::FullScreenGuard::enter_if_enabled();
    if !hud::is_fullscreen_active() {
        setup_scroll_region();
    }
    // Read the cache before the check can rewrite it: the banner shows what was already known, and
    // anything this run discovers arrives later through the input loop instead.
    let known_update = spavn::update::cached_notice();
    spavn::update::spawn_background_check();
    spavn::router::spawn_background_provider_discovery();
    spavn::tools::mcp_subagent::spawn_background_mcp_discovery();
    if !hud::is_fullscreen_active() {
        render_welcome_header(
            &endpoint,
            ctx.access,
            &ctx.default_host,
            &cwd,
            &session_name,
        );
    }
    if let Some(info) = known_update {
        hud::render_update_notice(&info);
    }
    if let Some(warning) = spavn::update::take_install_check_warning() {
        hud::emit_line(&format!("{YELLOW}{warning}{RESET}"));
    }

    if endpoint.needs_api_key() {
        hud::emit_line(&format!(
            "{}👋 {}{}",
            YELLOW,
            tr_en(
                "İlk kurulum: Henüz aktif bir API anahtarı veya yerel model yapılandırılmamış. Sağlayıcı kurulum sihirbazı açılıyor (/login)...",
                "First-run setup: No active API key or local model configured yet. Opening provider setup wizard (/login)..."
            ),
            RESET
        ));
        if let Some(new_model_key) = hud::interactive_provider_login(None) {
            endpoint = resolve_endpoint(&new_model_key);
            let key = endpoint.key.clone();
            let _ = spavn::config::update_user_config(|cfg| cfg.default_model = key);
            save_session_model(&session_file, &endpoint.key);
            if let Some(first) = messages.first_mut().filter(|m| m.role == "system") {
                *first = ChatMessage::system(cached_system_prompt(
                    &cwd,
                    endpoint.wants_compact_prompt(),
                ));
                rewrite_session(&session_file, &messages);
            }
        }
    }

    let mut quota_badge = hud::fetch_quick_quota_line_nonblocking();
    let mut cmd_history: Vec<String> = Vec::new();
    let mut active_role = AgentRoleKey::Auto;
    let mut prefill_input: Option<String> = None;

    if interactive_resume {
        if let Some(chosen_path) = interactive_select_session(&session_file) {
            let loaded = load_session(&chosen_path);
            if !loaded.is_empty() {
                session_file = chosen_path;
                ctx.session_path = Some(session_file.clone());
                session_name = session_file
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                messages = loaded;
                if !model_explicit {
                    if let Some(key) = load_session_model(&session_file) {
                        if key != endpoint.key {
                            endpoint = resolve_endpoint(&key);
                        }
                    }
                }
                save_session_model(&session_file, &endpoint.key);
                if let Some(first) = messages.first_mut().filter(|m| m.role == "system") {
                    *first = ChatMessage::system(cached_system_prompt(
                        &cwd,
                        endpoint.wants_compact_prompt(),
                    ));
                }
                hud::render_session_resume_preview(&session_file, &messages);
            }
        }
    } else if resume_last {
        hud::render_session_resume_preview(&session_file, &messages);
    }

    // A resumed session already has a topic in its last user turn; a fresh one keeps the
    // brand-only title until the first prompt arrives.
    if let Some(topic) = messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .and_then(|m| m.content.as_deref())
    {
        hud::set_window_topic(topic);
    }

    loop {
        if let Some(fresh) = hud::take_updated_quota_line() {
            quota_badge = fresh;
        }
        let max_win = endpoint.context_window_tokens();
        let cur_view = compact_messages_for_model(&messages, endpoint.is_local(), max_win);
        hud::set_context_window_usage(hud::estimate_messages_tokens(&cur_view), max_win);
        // Automatically pop next queued message if available and no edit prefill is pending!
        let mut input = if prefill_input.is_none() {
            if let Some(queued_msg) = spavn::state::pop_next_queued_message() {
                let remaining = queued_message_count();
                if hud::is_fullscreen_active() {
                    hud::push_notice(&format!(
                        "{}📥 {} ({} {}): {}{}{}",
                        GREEN,
                        tr_en("Sıradaki mesaj çalışıyor", "Running queued message"),
                        remaining,
                        tr_en("kaldı", "remaining"),
                        BOLD,
                        queued_msg,
                        RESET
                    ));
                    hud::fullscreen::repaint_live_stream();
                } else {
                    println!(
                        "\n{}📥 [Auto-running from queue ({} remaining)]: {}{}{}",
                        GREEN, remaining, BOLD, queued_msg, RESET
                    );
                }
                queued_msg
            } else {
                let draft = hud::take_spinner_draft();
                let ev = read_bottom_dock_input(
                    &endpoint,
                    &mut ctx.access,
                    &active_phase,
                    &ctx.default_host,
                    &quota_badge,
                    &cmd_history,
                    draft.as_deref(),
                    &cwd,
                    &session_name,
                    &messages,
                );
                match ev {
                    PromptEvent::Exit => {
                        reset_scroll_region();
                        break;
                    }
                    PromptEvent::CycleAccess => continue,
                    PromptEvent::CyclePhase => {
                        active_phase = active_phase.toggled();
                        ctx.phase = active_phase;
                        if hud::is_fullscreen_active() {
                            hud::fullscreen::push_toast(&format!(
                                "{} — {}",
                                active_phase.badge(),
                                tr_en("faz değişti", "phase changed")
                            ));
                        } else {
                            println!(
                                "\n{}{} — phase changed{}",
                                CYAN,
                                active_phase.badge(),
                                RESET
                            );
                        }
                        continue;
                    }
                    PromptEvent::ShowSkills => "/skills".to_string(),
                    PromptEvent::Reload => "/reload".to_string(),
                    PromptEvent::Submit(s) => s,
                }
            }
        } else {
            let pre = prefill_input.take();
            let ev = read_bottom_dock_input(
                &endpoint,
                &mut ctx.access,
                &active_phase,
                &ctx.default_host,
                &quota_badge,
                &cmd_history,
                pre.as_deref(),
                &cwd,
                &session_name,
                &messages,
            );
            match ev {
                PromptEvent::Exit => {
                    reset_scroll_region();
                    break;
                }
                PromptEvent::CycleAccess => continue,
                PromptEvent::CyclePhase => {
                    active_phase = active_phase.toggled();
                    ctx.phase = active_phase;
                    if hud::is_fullscreen_active() {
                        hud::fullscreen::push_toast(&format!(
                            "{} — {}",
                            active_phase.badge(),
                            tr_en("faz değişti", "phase changed")
                        ));
                    } else {
                        println!(
                            "\n{}{} — phase changed{}",
                            CYAN,
                            active_phase.badge(),
                            RESET
                        );
                    }
                    continue;
                }
                PromptEvent::ShowSkills => "/skills".to_string(),
                PromptEvent::Reload => "/reload".to_string(),
                PromptEvent::Submit(s) => s,
            }
        };

        if input.is_empty() {
            continue;
        }
        if input == "/" || input == "/menu" {
            if let Some(chosen_cmd) = interactive_select_slash_command() {
                input = chosen_cmd;
            } else {
                continue;
            }
        }
        cmd_history.push(input.clone());

        match dispatch_slash_command(
            &input,
            &mut SlashCtx {
                cwd: &cwd,
                endpoint: &mut endpoint,
                ctx: &mut ctx,
                active_phase: &mut active_phase,
                active_role: &mut active_role,
                show_thinking: &mut show_thinking,
                quota_badge: &mut quota_badge,
                prefill_input: &mut prefill_input,
                session_file: &mut session_file,
                session_name: &mut session_name,
                messages: &mut messages,
            },
        ) {
            SlashOutcome::ExitLoop => break,
            SlashOutcome::Handled => continue,
            SlashOutcome::NotSlash => {}
        }

        let (mut expanded_input, activated_skills) = expand_inline_skills(&input);
        let optional_role = (active_role != AgentRoleKey::Auto).then_some(active_role);
        if !endpoint.is_local() {
            let relevant_artifacts = retrieve_relevant_artifacts(&cwd, &input, 2);
            if !relevant_artifacts.is_empty() {
                let mut art_block = String::from("<spavn_knowledge_artifacts>\n");
                for a in &relevant_artifacts {
                    let mut unique_files = Vec::new();
                    for f in &a.files {
                        if !unique_files.contains(f) {
                            unique_files.push(f.clone());
                        }
                    }
                    art_block.push_str(&format!(
                        "- [{}] ({}): {}\n",
                        a.ts,
                        unique_files.join(", "),
                        a.summary
                    ));
                }
                art_block.push_str("</spavn_knowledge_artifacts>\n\n");
                expanded_input = format!("{}{}", art_block, expanded_input);
            }
        }
        if let Some(phase_preamble) = active_phase.preamble() {
            if let Some(r) = optional_role {
                if matches!(
                    r,
                    AgentRoleKey::Reviewer | AgentRoleKey::Security | AgentRoleKey::Docs
                ) {
                    expanded_input = format!("{}\n\n{}", r.preamble(), expanded_input);
                }
            }
            expanded_input = format!("{}\n\n{}", phase_preamble, expanded_input);
        } else if let Some(r) = optional_role {
            expanded_input = format!("{}\n\n{}", r.preamble(), expanded_input);
        }

        let user_header_badge = if active_phase == AgentPhase::Plan {
            active_phase.badge()
        } else {
            optional_role
                .map(|r| r.badge())
                .unwrap_or_else(|| active_role.badge())
        };
        if !hud::is_fullscreen_active() {
            let dragged_imgs = spavn::router::extract_dragged_images_info(&input);
            let mut display_input = input.clone();
            for img in &dragged_imgs {
                let escaped = img.path.replace(' ', "\\ ");
                display_input = display_input
                    .replace(&escaped, &format!("[🖼️ {}]", img.filename))
                    .replace(&img.path, &format!("[🖼️ {}]", img.filename));
            }
            let (_, term_cols) = hud::term_size();
            print!(
                "{}",
                hud::render_user_message_block(
                    &display_input,
                    user_header_badge,
                    &activated_skills,
                    term_cols,
                )
            );
            for img in &dragged_imgs {
                hud::render_inline_image_preview(img);
            }
        }
        ctx.current_model = endpoint.key.clone();
        ctx.current_prompt = input.clone();
        // Before the auto title lands the newest user line stays the topic; after it only the
        // title is, so a follow-up prompt never rewrites it.
        if let Some(title) = spavn::session_title::session_title() {
            hud::set_window_topic(&title);
        } else {
            if !messages.iter().any(|m| m.role == "user") {
                spavn::session_title::spawn_auto_title(&endpoint, &input);
            }
            hud::set_window_topic(&input);
        }
        let undo_before = ctx.undo_stack.len();

        let user_msg = ChatMessage::user(expanded_input);
        append_message(&session_file, &user_msg);
        messages.push(user_msg);
        if hud::is_fullscreen_active() {
            hud::clear_live_stream();
            hud::clear_notices();
            hud::fullscreen::scroll_to_bottom();
            hud::fullscreen::update_meta(
                &endpoint,
                ctx.access,
                &active_phase,
                &ctx.default_host,
                &quota_badge,
                &cwd,
                &session_name,
                &messages,
            );
            // Flush the cleared composer and newly submitted user bubble immediately before
            // entering context compaction / turn setup so Enter feels instantaneous.
            hud::fullscreen::render_live_spinner_fullscreen(
                spavn::config::tr_en("Düşünülüyor", "Thinking"),
                0.0,
                &[],
                0,
                queued_message_count(),
                None,
            );
        }
        ctx.session_path = Some(session_file.clone());
        if let Err(err) = run_agent_turn(
            &endpoint,
            &mut ctx,
            &mut messages,
            &session_file,
            show_thinking,
            Some(&quota_badge),
            false,
        ) {
            if hud::is_fullscreen_active() {
                hud::push_notice(&format!("{}✗ Hata: {}{}", RED, err, RESET));
            } else {
                eprintln!("\n{}✗ Hata: {}{}", RED, err, RESET);
            }
        }
        apply_new_context_if_requested(&mut ctx, &endpoint, &mut messages, &session_file);
        if hud::is_fullscreen_active() {
            hud::clear_live_stream();
        } else {
            hud::print_copy_hint();
        }

        if ctx.undo_stack.len() > undo_before {
            let touched: Vec<String> = ctx.undo_stack[undo_before..]
                .iter()
                .map(|u| u.target.clone())
                .collect();
            let summary = spavn::spavn_engine::turn_work_summary(&messages, &input);
            record_knowledge_artifact(&cwd, &touched, &summary);
        }
        draw_bottom_dock(&endpoint, ctx.access, &ctx.default_host, &quota_badge, "");
    }

    hud::restore_window_title();
}
