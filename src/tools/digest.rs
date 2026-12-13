//! Focus-aware page compression for research turns.
//!
//! A local model reading a 200 KB documentation page burns its context on navigation menus and
//! changelog boilerplate before it ever reaches the answer. When the operator wires a fast
//! summarizer through `digestModel`, the `web` and `read` fetch paths hand the page to that model
//! and keep only the part that answers the current request.
//!
//! Off by default: unset `digestModel` leaves the verbatim 10 K / 16 K caps exactly as they were,
//! and any summarizer failure (model unloaded, HTTP error, empty reply) falls back to the raw
//! page instead of failing the tool call.

use super::*;
use crate::router::{resolve_endpoint, stream_chat_completion, ChatMessage};

/// Longest page text kept verbatim when no summarizer is configured.
pub(crate) const VERBATIM_CAP_CHARS: usize = 10_000;
/// Longest page text fed to the summarizer. Large enough for a full manual chapter, small enough
/// that a 262 K-window drafter never has to truncate its own prompt.
pub(crate) const DIGEST_SOURCE_CAP_CHARS: usize = 400_000;
/// Pages below this length are already cheap to read verbatim; summarizing them only loses detail.
pub(crate) const DIGEST_TRIGGER_CHARS: usize = 24_000;
/// Ceiling on what the summarizer returns.
pub(crate) const DIGEST_MAX_CHARS: usize = 6_000;
/// Largest verbatim page text a big-window local model is given when no summarizer is configured.
pub(crate) const LOCAL_VERBATIM_CAP_CHARS: usize = 48_000;
/// Focus text handed to the summarizer.
const FOCUS_CAP_CHARS: usize = 1_200;

/// Configured summarizer model key (`digestModel`), trimmed; `None` means the feature is off.
pub(crate) fn digest_model() -> Option<String> {
    let raw = crate::config::load_user_config().digest_model?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// Whether a fetched page is worth sending through the summarizer.
///
/// Pure so the decision is testable without touching the global config or a live model.
pub(crate) fn should_digest(enabled: bool, text: &str) -> bool {
    enabled && text.chars().count() >= DIGEST_TRIGGER_CHARS
}

/// Cap for page text leaving the fetch path.
///
/// Three cases, cheapest first:
/// - a summarizer is configured → keep the whole document and let it decide;
/// - the turn model is local with a big window → scale with the window, because a 10 K fragment of
///   a manual page wastes a 262 K context;
/// - anything else (cloud, small local, ollama) → the caller's historical cap, since extra tokens
///   there cost money or push the model past its trained range.
pub(crate) fn fetch_cap(ctx: &ToolContext, verbatim: usize) -> usize {
    if digest_model().is_some() {
        return verbatim.max(DIGEST_SOURCE_CAP_CHARS);
    }
    let endpoint = resolve_endpoint(&ctx.current_model);
    if !endpoint.is_local() {
        return verbatim;
    }
    let window = endpoint.context_window_tokens();
    if window < 128_000 {
        return verbatim;
    }
    (window / 8).clamp(verbatim, LOCAL_VERBATIM_CAP_CHARS)
}

/// `(system, user)` prompt pair for one page digest. Pure: no I/O, no config access.
pub(crate) fn digest_prompt(focus: &str, url: &str, page: &str) -> (String, String) {
    let system = format!(
        "You compress one web page for an engineering agent that must answer a specific request.\n\
         Rules:\n\
         - Extract only what serves the request; drop navigation, cookie banners, ads, comment \
         threads, \"related articles\" and repeated boilerplate.\n\
         - Preserve exact identifiers verbatim: numbers, version strings, dates, file paths, \
         command lines, API and flag names, error messages.\n\
         - Keep every absolute URL you rely on. Never invent a URL, a version or a number that is \
         not on the page.\n\
         - If the page does not answer the request, reply with one line starting `NO_ANSWER:` and \
         say what the page does cover instead.\n\
         - Markdown bullets, no preamble, no closing summary. Reply in the language of the \
         request. Hard limit: {} characters.",
        DIGEST_MAX_CHARS
    );
    let focus = focus.trim();
    let focus = if focus.is_empty() {
        "(no explicit request; keep the page's own claims, numbers and links)"
    } else {
        focus
    };
    let focus: String = focus.chars().take(FOCUS_CAP_CHARS).collect();
    let user = format!(
        "<request>\n{focus}\n</request>\n\n<source>{url}</source>\n\n<page>\n{page}\n</page>"
    );
    (system, user)
}

/// Trim a summarizer reply into the text the main model will see, or `None` when nothing survived.
///
/// Drops a leading/trailing markdown fence the model may add and enforces [`DIGEST_MAX_CHARS`].
pub(crate) fn clean_digest(raw: &str) -> Option<String> {
    let mut text = raw.trim();
    if text.starts_with("```") {
        // Drop the opening fence line and any closing fence at the very end.
        text = text.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
        text = text.trim_end();
        if let Some(stripped) = text.strip_suffix("```") {
            text = stripped.trim_end();
        }
    }
    if text.is_empty() {
        return None;
    }
    let capped: String = text.chars().take(DIGEST_MAX_CHARS).collect();
    if capped.trim().is_empty() {
        return None;
    }
    Some(capped)
}

/// Summarize `page` against the request in flight, falling back to `None` on any failure.
///
/// The caller keeps the raw page when this returns `None`, so a broken summarizer degrades to the
/// historical behaviour rather than an empty tool result.
pub(crate) fn run_digest(model: &str, focus: &str, url: &str, page: &str) -> Option<String> {
    let endpoint = resolve_endpoint(model);
    let (system, user) = digest_prompt(focus, url, page);
    let tools = serde_json::json!([]);
    let mut out = String::new();
    crate::hud::set_spinner_label(&format!("🗜️  {} · sayfa özeti", model));
    let result = stream_chat_completion(
        &endpoint,
        &[ChatMessage::system(system), ChatMessage::user(user)],
        &tools,
        |_| {},
        |delta| out.push_str(delta),
    );
    if result.is_err() || crate::is_interrupted() {
        return None;
    }
    clean_digest(&out)
}

/// Post-process one fetched page: summarize it when configured and long enough, else pass through.
///
/// `verbatim_cap` is the caller's historical limit (10 K for `web`, 16 K for `read`), used when the
/// summarizer is off or the page is small.
pub(crate) fn compress_fetched_page(
    ctx: &ToolContext,
    url: &str,
    text: String,
    verbatim_cap: usize,
) -> String {
    let Some(model) = digest_model() else {
        return text;
    };
    if !should_digest(true, &text) {
        return text;
    }
    let Some(digest) = run_digest(&model, &ctx.current_prompt, url, &text) else {
        let fallback_cap = fetch_cap(ctx, verbatim_cap);
        let capped: String = text.chars().take(fallback_cap).collect();
        return format!(
            "{}\n...[SPAVN digest: summarizer `{}` failed, showing the first {} chars]...",
            capped, model, fallback_cap
        );
    };
    format!(
        "{}\n\n...[SPAVN digest: {} chars of {} compressed by `{}`]...",
        digest,
        text.chars().count(),
        url,
        model
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_stays_off_below_the_trigger_and_when_disabled() {
        let big = "x".repeat(DIGEST_TRIGGER_CHARS - 1);
        assert!(!should_digest(true, &big));
        assert!(!should_digest(
            false,
            &"x".repeat(DIGEST_TRIGGER_CHARS + 10)
        ));
        assert!(should_digest(true, &"x".repeat(DIGEST_TRIGGER_CHARS)));
    }

    #[test]
    fn digest_prompt_keeps_the_request_bounded_and_names_the_source() {
        let long_focus = "a".repeat(FOCUS_CAP_CHARS + 500);
        let (system, user) = digest_prompt(&long_focus, "https://example.com/doc", "body");
        assert!(system.contains(&DIGEST_MAX_CHARS.to_string()));
        assert!(system.contains("Never invent a URL"));
        assert!(user.contains("<source>https://example.com/doc</source>"));
        assert!(user.contains("<page>\nbody\n</page>"));
        // Only the focus section is capped; tags and the URL carry their own letters.
        let focus_block = user.split("<request>").nth(1).unwrap();
        let focus_block = focus_block.split("</request>").next().unwrap();
        assert_eq!(focus_block.matches('a').count(), FOCUS_CAP_CHARS);
    }

    #[test]
    fn digest_prompt_falls_back_when_no_request_is_known() {
        let (_, user) = digest_prompt("   ", "https://example.com", "body");
        assert!(user.contains("no explicit request"), "{user}");
    }

    #[test]
    fn clean_digest_strips_fences_and_caps_length() {
        assert_eq!(
            clean_digest("```markdown\n- a\n- b\n```").as_deref(),
            Some("- a\n- b")
        );
        assert_eq!(clean_digest("   \n\n"), None);
        let huge = "z".repeat(DIGEST_MAX_CHARS + 250);
        let cleaned = clean_digest(&huge).unwrap();
        assert_eq!(cleaned.chars().count(), DIGEST_MAX_CHARS);
        assert!(cleaned.is_char_boundary(cleaned.len()));
    }

    #[test]
    fn fetch_cap_never_shrinks_the_caller_limit() {
        // No `digestModel` in the test config and a non-local `default` model: the historical cap
        // must survive untouched for every caller.
        let ctx = ToolContext::new(
            AccessMode::Sovereign,
            "local".to_string(),
            std::env::temp_dir(),
            crate::spavn_engine::AgentPhase::Code,
        );
        assert!(fetch_cap(&ctx, VERBATIM_CAP_CHARS) >= VERBATIM_CAP_CHARS);
    }

    /// Live check against a real summarizer. Opt in with
    /// `SPAVN_LIVE_DIGEST_MODEL=local:<model> cargo test --lib live_digest -- --ignored --nocapture`
    /// so the default suite never needs a GPU or a running server.
    #[test]
    #[ignore]
    fn live_digest_compresses_a_long_page_through_the_configured_endpoint() {
        let Ok(model) = std::env::var("SPAVN_LIVE_DIGEST_MODEL") else {
            eprintln!("skipped: SPAVN_LIVE_DIGEST_MODEL unset");
            return;
        };
        let page = format!(
            "{}\n\nRelease 2.9.4 (2026-03-02) adds `--spec-type draft-mtp` and raises the default \
             `-ub` batch to 512. See https://example.com/releases/2.9.4 for the full changelog.\n\n{}",
            "Navigation: Home | Docs | Blog | Pricing | Careers | Login\n".repeat(400),
            "Footer: © 2026 Example Inc. Privacy. Terms.\n".repeat(400),
        );
        assert!(should_digest(true, &page), "page must exceed the trigger");
        let started = std::time::Instant::now();
        let digest = run_digest(
            &model,
            "which flag enables MTP drafting?",
            "https://example.com/doc",
            &page,
        )
        .expect("live summarizer returned nothing");
        eprintln!(
            "digest: {} chars in {:.1}s\n---\n{}",
            digest.chars().count(),
            started.elapsed().as_secs_f32(),
            digest
        );
        assert!(digest.chars().count() <= DIGEST_MAX_CHARS);
    }
}
