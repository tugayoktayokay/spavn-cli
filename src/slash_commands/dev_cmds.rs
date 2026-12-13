use super::*;

pub(super) fn cmd_quota(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let quota_badge = &mut *c.quota_badge;
    if input == "/quota" || input == "/q" {
        render_full_quota_card();
        *quota_badge = fetch_quick_quota_line();
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_fleet(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/fleet" || input == "/f" {
        render_fleet_radar();
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_bench(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_copy(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_diff(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_commit(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_undo(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_todo(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_role_shortcuts(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_role(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_role_set(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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
                    "Kullanım: /role <auto|coder|research|reviewer|security|test|docs|refactor> [isteğe bağlı görev]",
                    "Usage: /role <auto|coder|research|reviewer|security|test|docs|refactor> [optional task]"
                ),
                RESET
            );
        }
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_janitor(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    if input == "/janitor" || input == "/j" {
        render_janitor_panel(cwd);
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_audit(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/audit" {
        render_audit_panel(None);
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_audit_file(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if let Some(file_flt) = input
        .strip_prefix("/blame ")
        .or_else(|| input.strip_prefix("/audit "))
    {
        render_audit_panel(Some(file_flt.trim()));
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_blame_panel(_c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    if input == "/blame" {
        render_audit_panel(None);
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_wiki(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    if input == "/wiki" || input == "/w" {
        render_repo_wiki(cwd);
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_pins(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    if input == "/pin" || input == "/pins" || input == "/p" {
        render_pins_panel(cwd);
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_pin_add(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_unpin(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_goals(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
    let cwd = c.cwd;
    if input == "/goal" || input == "/goals" || input == "/g" {
        render_goals_panel(cwd);
        return Some(SlashOutcome::Handled);
    }
    None
}

pub(super) fn cmd_goal_done(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

pub(super) fn cmd_goal_add(c: &mut SlashCtx<'_>, input: &str) -> Option<SlashOutcome> {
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

/// Heuristic Conventional-Commit message derived from the changed file list.
pub(super) fn suggest_commit_message(changed_files: &[String]) -> String {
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
