use super::*;

pub(super) fn cmd_byok(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_lang(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let messages = &mut *c.messages;
    if matches!(input, "/lang" | "/language" | "/dil") {
        if let Some(chosen_lang) = interactive_select_language() {
            let sys_msg =
                ChatMessage::system(cached_system_prompt(cwd, endpoint.wants_compact_prompt()));
            if messages.first().is_some_and(|m| m.role == "system") {
                messages[0] = sys_msg;
            } else {
                messages.insert(0, sys_msg);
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

pub(super) fn cmd_lang_switch(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let messages = &mut *c.messages;
    if input == "/en" || input == "/tr" {
        let lang = input.trim_start_matches('/').to_string();
        let _ = config::update_user_config(|cfg| cfg.language = lang);
        let sys_msg =
            ChatMessage::system(cached_system_prompt(cwd, endpoint.wants_compact_prompt()));
        if messages.first().is_some_and(|m| m.role == "system") {
            messages[0] = sys_msg;
        } else {
            messages.insert(0, sys_msg);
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

pub(super) fn cmd_queue_list(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let prefill_input = &mut *c.prefill_input;
    if input == "/queue" || input == "/qlist" || input == "/qedit" {
        if let QueueAction::EditMessage(msg_to_edit) = interactive_queue_manager() {
            *prefill_input = Some(msg_to_edit);
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_queue_clear(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_queue_pop(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_queue_add(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_skills(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_skill_add(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_skill_show(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_skill_rm(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if let Some(rest) = input.strip_prefix("/skill rm ") {
        match remove_custom_skill(rest) {
            Ok(()) => println!("\n{}🗑️  Yetenek silindi: @{}{}", GREEN, rest.trim(), RESET),
            Err(e) => println!("\n{}✗ {}{}", YELLOW, e, RESET),
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_access(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_access_set(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_plan(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_model_picker(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_model_default(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_model_set(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_host(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_host_set(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_think(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_recap(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_compact(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let endpoint = &mut *c.endpoint;
    let session_file = &mut *c.session_file;
    let messages = &mut *c.messages;
    if input == "/compact" || input == "/c" {
        let _ = crate::session::archive_session_before_compact(session_file);
        perform_manual_compact(endpoint, messages, None);
        rewrite_session(session_file, messages);
        crate::memory::invalidate_system_prompt_cache();
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_compact_focus(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let endpoint = &mut *c.endpoint;
    let session_file = &mut *c.session_file;
    let messages = &mut *c.messages;
    if let Some(focus) = input
        .strip_prefix("/compact ")
        .or_else(|| input.strip_prefix("/c "))
    {
        let _ = crate::session::archive_session_before_compact(session_file);
        perform_manual_compact(endpoint, messages, Some(focus.trim()));
        rewrite_session(session_file, messages);
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_resume(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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
                crate::clear_steer_messages();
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

pub(super) fn cmd_new(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let ctx = &mut *c.ctx;
    let session_file = &mut *c.session_file;
    let session_name = &mut *c.session_name;
    let messages = &mut *c.messages;
    if input == "/new" || input == "/n" {
        crate::clear_live_tasks();
        crate::clear_queued_messages();
        crate::clear_steer_messages();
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

pub(super) fn collect_user_turn_indices(messages: &[ChatMessage]) -> Vec<usize> {
    messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "user")
        .map(|(i, _)| i)
        .collect()
}

pub(super) fn slice_messages_through_user_turn(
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

pub(super) fn cmd_fork(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_clear(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    let endpoint = &mut *c.endpoint;
    let ctx = &mut *c.ctx;
    let session_file = &mut *c.session_file;
    let session_name = &mut *c.session_name;
    let messages = &mut *c.messages;
    if input == "/clear" {
        crate::clear_live_tasks();
        crate::clear_queued_messages();
        crate::clear_steer_messages();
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

pub(super) fn cmd_jobs(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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
