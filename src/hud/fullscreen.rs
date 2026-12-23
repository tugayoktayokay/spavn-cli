//! Full-Screen Alternate-Screen TUI Compositor & Viewport Engine.
//!
//! Renders SPAVN as a cohesive, tear-free full-screen terminal application:
//! - Fixed TrueColor Top Command Bar (brand, project/git branch, model, mode/phase, scroll pill)
//! - Responsive Scrollable Main Viewport (centered Bento Welcome when empty, dynamically
//!   re-wrapped conversation + live streaming/toolcard transcript when active, scrollbar)
//! - Collapsible Right Telemetry Sidebar (`Ctrl+B`, auto-shown when `cols >= 98`)
//! - Floating Bottom Composer with `@`/`/` overlay popup and synchronized cursor placement
//!
//! Uses DEC synchronized output (`\x1b[?2026h` / `\x1b[?2026l`) and row-level diffing so only
//! changed rows are emitted on each frame (60fps smooth, zero flicker).

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI8, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::ansi::{trailing_ansi_state, truncate_ansi_to_width, visible_width, BOLD, RESET};
use crate::hud::frame::{ALT_ENTER, ALT_LEAVE, SYNC_END, SYNC_START};
use crate::hud::theme::{clean_badge_label, render_user_message_block, theme};
use crate::hud::{
    format_token_short, strip_internal_tags_for_display, term_size, MAX_CONTEXT_TOKENS,
    USED_CONTEXT_TOKENS,
};
use crate::markdown::MarkdownStreamRenderer;
use crate::router::{ChatMessage, ModelEndpoint};
use crate::spavn_engine::AgentPhase;
use crate::tools::AccessMode;

/// Enable SGR mouse tracking (wheel + click + left-button drag) in full-screen mode.
/// Never enables `?1003h` (any-motion) or OSC 22 pointer overrides so terminal link/cursor
/// handling stays clean (matching OMP).
const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1003l\x1b[?1006l\x1b[?1002l\x1b[?1000l";

/// Runtime override for fullscreen mouse tracking: `-1` = follow env/config, `0` = off, `1` = on.
static FULLSCREEN_MOUSE_OVERRIDE: AtomicI8 = AtomicI8::new(-1);

/// Returns whether SGR mouse reporting should be enabled in full-screen mode.
pub fn wants_fullscreen_mouse() -> bool {
    match FULLSCREEN_MOUSE_OVERRIDE.load(Ordering::Relaxed) {
        0 => return false,
        1 => return true,
        _ => {}
    }
    if let Ok(v) = std::env::var("SPAVN_FULLSCREEN_MOUSE") {
        let low = v.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "0" | "false" | "off" | "no") {
            return false;
        }
        if matches!(low.as_str(), "1" | "true" | "on" | "yes") {
            return true;
        }
    }
    crate::config::load_user_config().fullscreen_mouse
}

/// Enables or disables SGR mouse reporting in full-screen mode at runtime (`/tui mouse on|off`).
pub fn set_fullscreen_mouse(enabled: bool) {
    FULLSCREEN_MOUSE_OVERRIDE.store(if enabled { 1 } else { 0 }, Ordering::SeqCst);
    if is_fullscreen_active() {
        print!("{}", if enabled { MOUSE_ON } else { MOUSE_OFF });
        let _ = io::stdout().flush();
    }
}

fn mouse_on_seq() -> &'static str {
    if wants_fullscreen_mouse() {
        MOUSE_ON
    } else {
        ""
    }
}
const PASTE_ON: &str = "\x1b[?2004h";
const PASTE_OFF: &str = "\x1b[?2004l";

/// Minimum terminal width to display the right telemetry sidebar (`Ctrl+B`).
pub const SIDEBAR_MIN_COLS: usize = 78;
/// Default width of the right telemetry sidebar when open.
pub const SIDEBAR_WIDTH: usize = 32;

static FULLSCREEN_ACTIVE: AtomicBool = AtomicBool::new(false);
/// OMP-first default: full-width single-column chat with the bottom status footer;
/// press `Ctrl+B` (or click `▢` in the top bar) whenever you want the telemetry sidebar.
static SIDEBAR_USER_ENABLED: AtomicBool = AtomicBool::new(false);
/// Narrow-screen (`cols < SIDEBAR_MIN_COLS`) floating overlay sidebar state (OpenCode-style).
static SIDEBAR_OVERLAY: AtomicBool = AtomicBool::new(false);
/// 1-based starting column of the narrow-screen overlay panel (0 when hidden).
static SIDEBAR_OVERLAY_START_COL: AtomicUsize = AtomicUsize::new(0);
static SCROLL_OFFSET: AtomicUsize = AtomicUsize::new(0);
static MAX_SCROLL_OFFSET: AtomicUsize = AtomicUsize::new(0);
static LAST_BODY_HEIGHT: AtomicUsize = AtomicUsize::new(20);
static LAST_MAIN_TEXT_WIDTH: AtomicUsize = AtomicUsize::new(80);
static LAST_TOTAL_LINES: AtomicUsize = AtomicUsize::new(0);
/// 1-based column of the visible scrollbar (0 when hidden).
static SCROLLBAR_COL: AtomicUsize = AtomicUsize::new(0);
static SCROLLBAR_DRAGGING: AtomicBool = AtomicBool::new(false);

/// Rendered ANSI rows of the currently visible chat viewport (`row 3..3+body_rows`),
/// used on-demand for drag-to-select text extraction and unmodified same-cell link clicks.
static LAST_VIEWPORT_ANSI_ROWS: LazyLock<Mutex<Vec<String>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

/// Active in-app mouse drag selection inside the chat viewport (1-based `(col, row)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ViewportSelection {
    /// `(col, row)`; `row` is `screen row + VIEWPORT_START`, so it names a line of the transcript
    /// and keeps pointing at the same text when the view scrolls or new output arrives.
    anchor: (usize, usize),
    focus: (usize, usize),
    dragging: bool,
    /// Text width the rows were wrapped at; a resize re-wraps them, which voids the selection.
    width: usize,
}

/// Transcript index of the first visible chat row, kept by the renderer.
static VIEWPORT_START: AtomicUsize = AtomicUsize::new(0);

/// Every wrapped transcript line of the last frame. A selection is copied from here, not from the
/// rows that happen to be on screen, so it can span more than one screenful.
static LAST_ALL_LINES: LazyLock<Mutex<std::sync::Arc<Vec<String>>>> =
    LazyLock::new(|| Mutex::new(std::sync::Arc::new(Vec::new())));

/// `-1` while a drag is held above the chat viewport, `1` below it, `0` otherwise.
static DRAG_EDGE: AtomicI8 = AtomicI8::new(0);

/// Lines scrolled per tick while a drag is held outside the viewport.
const AUTOSCROLL_STEP: usize = 2;

/// Where the chat viewport sits on screen and in the transcript.
#[derive(Clone, Copy)]
struct ViewGeom {
    body_h: usize,
    text_w: usize,
    start: usize,
}

impl ViewGeom {
    fn load() -> Self {
        ViewGeom {
            body_h: LAST_BODY_HEIGHT.load(Ordering::Relaxed),
            text_w: LAST_MAIN_TEXT_WIDTH.load(Ordering::Relaxed),
            start: VIEWPORT_START.load(Ordering::Relaxed),
        }
    }

    fn in_body(&self, col: usize, row: usize) -> bool {
        row >= 3 && row < 3 + self.body_h && col >= 1 && col <= self.text_w
    }

    /// Transcript row of a screen row.
    fn content_row(&self, screen_row: usize) -> usize {
        screen_row + self.start
    }

    /// Which side of the viewport a screen row lies on.
    fn edge(&self, row: usize) -> i8 {
        if row < 3 {
            -1
        } else if row >= 3 + self.body_h {
            1
        } else {
            0
        }
    }

    /// The pointer pulled back inside the viewport.
    fn clamp(&self, col: usize, row: usize) -> (usize, usize) {
        (
            col.clamp(1, self.text_w.max(1)),
            row.clamp(3, 3 + self.body_h.saturating_sub(1)),
        )
    }

    /// Transcript row at the viewport edge a held drag is pushing against.
    fn edge_row(&self, edge: i8) -> usize {
        self.content_row(if edge < 0 { 3 } else { 3 + self.body_h - 1 })
    }
}

/// New first-visible index after the scroll offset moved from `before` to `after`
/// (a larger offset shows older text, so the start moves up).
fn start_after_scroll(start: usize, before: usize, after: usize) -> usize {
    (start + before).saturating_sub(after)
}

static VIEWPORT_SELECTION: LazyLock<Mutex<Option<ViewportSelection>>> =
    LazyLock::new(|| Mutex::new(None));

/// Cell where an unmodified left mouse press started (OpenCode `features/links.rs` rule:
/// only an unmodified press + release on the exact same cell with no drag opens a link).
static PRESSED_CELL: LazyLock<Mutex<Option<(usize, usize)>>> = LazyLock::new(|| Mutex::new(None));

/// Context snapshot shared with `LiveSpinner` so streaming frames paint the exact same
/// Top Bar + Sidebar + Chat + Composer layout without needing extra parameters.
#[derive(Clone, Default)]
pub struct FullScreenMeta {
    pub model_key: String,
    pub access_badge: String,
    pub phase_badge: String,
    pub default_host: String,
    pub quota_badge: String,
    pub cwd: String,
    pub session_name: String,
    pub message_count: usize,
    pub turn_count: usize,
    pub last_messages: Vec<ChatMessage>,
}

static META_STORE: LazyLock<Mutex<FullScreenMeta>> =
    LazyLock::new(|| Mutex::new(FullScreenMeta::default()));

/// One ordered slice of the live transcript: pre-rendered ANSI chrome (assistant header,
/// thinking box, tool cards) or raw assistant markdown that is rendered per frame through the
/// same chat markdown path committed messages use.
enum LiveSegment {
    Ansi(Vec<String>),
    Markdown(String),
}

/// Live streaming / toolcard / system lines accumulated during the active turn.
#[derive(Default)]
struct LiveTranscript {
    segments: Vec<LiveSegment>,
    partial: String,
    notices: Vec<String>,
}

impl LiveTranscript {
    fn push_ansi_line(&mut self, line: String) {
        match self.segments.last_mut() {
            Some(LiveSegment::Ansi(lines)) => lines.push(line),
            _ => self.segments.push(LiveSegment::Ansi(vec![line])),
        }
        self.trim_ansi_cap();
    }

    /// Moves any half-written ANSI line into its segment before a markdown slice starts, so
    /// segment order always matches emission order.
    fn flush_partial_ansi(&mut self) {
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.push_ansi_line(line);
        }
    }

    /// Appends a raw markdown delta into the trailing markdown segment (or opens a new one).
    fn push_markdown(&mut self, delta: &str) {
        self.flush_partial_ansi();
        match self.segments.last_mut() {
            Some(LiveSegment::Markdown(md)) => md.push_str(delta),
            _ => self.segments.push(LiveSegment::Markdown(delta.to_string())),
        }
    }

    /// Keeps memory bounded: ANSI chrome past 6000 lines is dropped from the oldest segment.
    fn trim_ansi_cap(&mut self) {
        let ansi_total: usize = self
            .segments
            .iter()
            .map(|s| match s {
                LiveSegment::Ansi(lines) => lines.len(),
                LiveSegment::Markdown(_) => 0,
            })
            .sum();
        if ansi_total <= 6000 {
            return;
        }
        let mut drop_n = ansi_total - 4500;
        while drop_n > 0 {
            let Some(first) = self.segments.first_mut() else {
                break;
            };
            match first {
                LiveSegment::Ansi(lines) => {
                    let take = drop_n.min(lines.len());
                    lines.drain(0..take);
                    drop_n -= take;
                    if lines.is_empty() {
                        self.segments.remove(0);
                    }
                }
                LiveSegment::Markdown(_) => {
                    self.segments.remove(0);
                }
            }
        }
    }
}

static LIVE_TRANSCRIPT: LazyLock<Mutex<LiveTranscript>> =
    LazyLock::new(|| Mutex::new(LiveTranscript::default()));

/// Full-screen row-diff buffer so unchanged rows emit zero bytes.
#[derive(Default)]
struct ScreenDiff {
    rows: usize,
    cols: usize,
    prev_lines: Vec<String>,
}

static SCREEN_DIFF: LazyLock<Mutex<ScreenDiff>> =
    LazyLock::new(|| Mutex::new(ScreenDiff::default()));

type GitInfoCache = Option<(String, Instant, String, usize)>;
/// Cached git status (`branch`, `dirty_count`) refreshed at most every 5 seconds.
static GIT_INFO_CACHE: LazyLock<Mutex<GitInfoCache>> = LazyLock::new(|| Mutex::new(None));

type GitDiffCache = Option<(String, Instant, Vec<(String, usize, usize)>)>;
/// Cached git diff numstat `(short_path, added, deleted)` refreshed at most every 5 seconds.
static GIT_DIFF_CACHE: LazyLock<Mutex<GitDiffCache>> = LazyLock::new(|| Mutex::new(None));

/// Rolling speed samples `(tok_per_sec, ttft_ms)` for the live sidebar sparkline.
static SPEED_HISTORY: LazyLock<Mutex<Vec<(f64, u128)>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Active floating toast notifications `(text, created_at)` shown top-right for 4.5s.
static TOAST_QUEUE: LazyLock<Mutex<Vec<(String, Instant)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

type MdRenderCache = HashMap<(u64, usize, u8), Vec<String>>;
/// Memoized rendered & wrapped markdown lines keyed by `(content_hash, content_w, theme_slot)`.
static MD_RENDER_CACHE: LazyLock<Mutex<MdRenderCache>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Records a completed turn's throughput for the live sidebar sparkline.
pub fn record_turn_speed(tok_per_sec: f64, ttft_ms: u128) {
    if !tok_per_sec.is_finite() || tok_per_sec <= 0.0 {
        return;
    }
    if let Ok(mut hist) = SPEED_HISTORY.lock() {
        hist.push((tok_per_sec, ttft_ms));
        if hist.len() > 14 {
            let drop_n = hist.len() - 14;
            hist.drain(0..drop_n);
        }
    }
}

/// Shows a transient floating toast notification in the top-right of the viewport (4.5s TTL).
pub fn push_toast(text: &str) {
    let clean = text.trim();
    if clean.is_empty() {
        return;
    }
    if let Ok(mut q) = TOAST_QUEUE.lock() {
        q.push((clean.to_string(), Instant::now()));
        if q.len() > 3 {
            let drop_n = q.len() - 3;
            q.drain(0..drop_n);
        }
    }
}

fn agent_display_name() -> String {
    crate::config::agent_display_name()
}

/// Renders a compact Unicode block sparkline (`▁▂▃▄▅▆▇█`) from positive throughput samples.
pub fn render_sparkline(samples: &[f64]) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if samples.is_empty() {
        return String::new();
    }
    let min_v = samples.iter().copied().fold(f64::INFINITY, f64::min);
    let max_v = samples.iter().copied().fold(0.0_f64, f64::max);
    let span = (max_v - min_v).max(1.0);
    samples
        .iter()
        .map(|&v| {
            let norm = ((v - min_v) / span).clamp(0.0, 1.0);
            let idx = (norm * 7.0).round() as usize;
            BARS[idx.min(7)]
        })
        .collect()
}

/// Returns whether full-screen alt-screen TUI mode is enabled by env or config.
///
/// Default is `true` (`fullscreen` 60fps TrueColor App TUI). Opt out via
/// `SPAVN_TUI_MODE=inline` (or `SPAVN_TUI=inline`) or `"tuiMode": "inline"` in `~/.spavn/config.json`.
pub fn wants_fullscreen_tui() -> bool {
    if !crate::hud::stdin_is_tty() {
        return false;
    }
    if std::env::var("TERM")
        .map(|t| t.trim().eq_ignore_ascii_case("dumb"))
        .unwrap_or(false)
    {
        return false;
    }
    for var in ["SPAVN_TUI_MODE", "SPAVN_TUI"] {
        if let Ok(v) = std::env::var(var) {
            let low = v.trim().to_ascii_lowercase();
            if matches!(low.as_str(), "fullscreen" | "full" | "alt" | "1" | "true") {
                return true;
            }
            if matches!(low.as_str(), "inline" | "classic" | "off" | "0" | "false") {
                return false;
            }
        }
    }
    let cfg_mode = crate::config::load_user_config()
        .tui_mode
        .trim()
        .to_ascii_lowercase();
    !matches!(
        cfg_mode.as_str(),
        "inline" | "classic" | "off" | "0" | "false"
    )
}

/// Returns whether the full-screen alternate-screen compositor is currently active.
pub fn is_fullscreen_active() -> bool {
    FULLSCREEN_ACTIVE.load(Ordering::Relaxed)
}

/// Toggles the right telemetry sidebar (`Ctrl+B`) and returns the new visibility flag.
pub fn toggle_sidebar() -> bool {
    let (_, cols) = term_size();
    toggle_sidebar_for_width(cols)
}

/// Toggles docked sidebar on wide screens or floating overlay sidebar on narrow screens.
pub fn toggle_sidebar_for_width(cols: usize) -> bool {
    invalidate_screen_diff();
    if cols >= SIDEBAR_MIN_COLS {
        SIDEBAR_OVERLAY.store(false, Ordering::SeqCst);
        SIDEBAR_OVERLAY_START_COL.store(0, Ordering::SeqCst);
        !SIDEBAR_USER_ENABLED.fetch_xor(true, Ordering::SeqCst)
    } else {
        !SIDEBAR_OVERLAY.fetch_xor(true, Ordering::SeqCst)
    }
}

pub fn is_sidebar_enabled() -> bool {
    SIDEBAR_USER_ENABLED.load(Ordering::Relaxed)
}

pub fn is_sidebar_overlay_open() -> bool {
    SIDEBAR_OVERLAY.load(Ordering::Relaxed)
}

pub fn close_sidebar_overlay() -> bool {
    if SIDEBAR_OVERLAY.swap(false, Ordering::SeqCst) {
        SIDEBAR_OVERLAY_START_COL.store(0, Ordering::SeqCst);
        invalidate_screen_diff();
        true
    } else {
        false
    }
}

/// Clears any active in-app viewport text selection.
pub fn clear_viewport_selection() -> bool {
    if let Ok(mut sel) = VIEWPORT_SELECTION.lock() {
        if sel.take().is_some() {
            return true;
        }
    }
    false
}

pub fn scroll_up(lines: usize) {
    let max = MAX_SCROLL_OFFSET.load(Ordering::Relaxed);
    let cur = SCROLL_OFFSET.load(Ordering::Relaxed);
    let next = cur.saturating_add(lines).min(max);
    SCROLL_OFFSET.store(next, Ordering::Relaxed);
}

pub fn scroll_down(lines: usize) {
    let cur = SCROLL_OFFSET.load(Ordering::Relaxed);
    SCROLL_OFFSET.store(cur.saturating_sub(lines), Ordering::Relaxed);
}

pub fn scroll_to_bottom() {
    SCROLL_OFFSET.store(0, Ordering::Relaxed);
}

pub fn scroll_to_top() {
    let max = MAX_SCROLL_OFFSET.load(Ordering::Relaxed);
    SCROLL_OFFSET.store(max, Ordering::Relaxed);
}

pub fn scroll_page_up() {
    let page = LAST_BODY_HEIGHT
        .load(Ordering::Relaxed)
        .saturating_sub(2)
        .max(4);
    scroll_up(page);
}

pub fn scroll_page_down() {
    let page = LAST_BODY_HEIGHT
        .load(Ordering::Relaxed)
        .saturating_sub(2)
        .max(4);
    scroll_down(page);
}

pub fn current_scroll_offset() -> usize {
    SCROLL_OFFSET.load(Ordering::Relaxed)
}

/// Forces the next frame to repaint every row cleanly (e.g. after theme switch or modal exit).
pub fn invalidate_screen_diff() {
    if let Ok(mut d) = SCREEN_DIFF.lock() {
        d.prev_lines.clear();
        d.rows = 0;
        d.cols = 0;
    }
}

/// Temporarily disables SGR mouse/paste reporting while a modal or picker owns stdin so
/// pointer motion/wheel events never echo as `^[[<...` or trigger spurious Esc cancellations.
pub(crate) fn suspend_mouse_tracking() {
    if is_fullscreen_active() {
        print!("{}{}", MOUSE_OFF, PASTE_OFF);
        let _ = io::stdout().flush();
    }
}

/// Restores SGR mouse/paste reporting after a Full-Screen modal or picker exits.
pub(crate) fn resume_mouse_tracking() {
    if is_fullscreen_active() {
        engage_fullscreen_termios();
        print!("{}{}", mouse_on_seq(), PASTE_ON);
        let _ = io::stdout().flush();
    }
}

/// Original termios captured on `enter_fullscreen()` and restored on `leave_fullscreen()`.
/// Holding `-ICANON -ECHO -ECHOCTL` continuously for the entire fullscreen session prevents
/// the PTY kernel from ever echoing SGR mouse packets as `^[[<65;65;18M` between
/// `read_bottom_dock_input`, `LiveSpinner`, and modal/tool transitions.
static FS_ORIG_TERMIOS: LazyLock<Mutex<Option<crate::hud::dock::Termios>>> =
    LazyLock::new(|| Mutex::new(None));

fn engage_fullscreen_termios() {
    #[cfg(not(test))]
    {
        let mut orig = crate::hud::dock::empty_termios();
        if unsafe { crate::hud::dock::tcgetattr(0, &mut orig) == 0 } {
            if let Ok(mut slot) = FS_ORIG_TERMIOS.lock() {
                if slot.is_none() {
                    *slot = Some(orig);
                }
            }
            crate::hud::dock::enter_raw_mode(&orig, 0);
        }
    }
}

fn restore_fullscreen_termios() {
    #[cfg(not(test))]
    {
        if let Ok(mut slot) = FS_ORIG_TERMIOS.lock() {
            if let Some(orig) = slot.take() {
                unsafe {
                    crate::hud::dock::tcsetattr(0, crate::hud::dock::TCSANOW, &orig);
                }
            }
        }
    }
}

/// Temporarily restores the user's cooked/echo termios for canonical line prompts
/// (`read_line`) while mouse tracking is suspended, then re-engages fullscreen raw mode.
pub(crate) fn with_cooked_termios<T>(f: impl FnOnce() -> T) -> T {
    if !is_fullscreen_active() {
        return f();
    }
    let saved = FS_ORIG_TERMIOS.lock().ok().and_then(|s| *s);
    if let Some(orig) = saved {
        unsafe {
            crate::hud::dock::tcsetattr(0, crate::hud::dock::TCSANOW, &orig);
        }
    }
    let res = f();
    if is_fullscreen_active() {
        if let Some(orig) = saved {
            crate::hud::dock::enter_raw_mode(&orig, 0);
        } else {
            engage_fullscreen_termios();
        }
    }
    res
}

/// Enters the full-screen alternate screen buffer with SGR mouse scroll & bracketed paste.
pub fn enter_fullscreen() {
    if FULLSCREEN_ACTIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    engage_fullscreen_termios();
    invalidate_screen_diff();
    print!(
        "{}{}{}\x1b[r\x1b[2J\x1b[3J\x1b[H",
        ALT_ENTER,
        mouse_on_seq(),
        PASTE_ON
    );
    let _ = io::stdout().flush();
}

/// Leaves the full-screen alternate screen buffer and restores terminal modes.
pub fn leave_fullscreen() {
    if !FULLSCREEN_ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    invalidate_screen_diff();
    print!(
        "{}{}{}\x1b[r\x1b[?2026l\x1b[?7h\x1b[?25h{}",
        MOUSE_OFF, PASTE_OFF, RESET, ALT_LEAVE
    );
    let _ = io::stdout().flush();
    restore_fullscreen_termios();
}

/// RAII guard guaranteeing the terminal leaves full-screen mode on normal return or panic.
pub struct FullScreenGuard {
    owned: bool,
}

impl FullScreenGuard {
    pub fn enter_if_enabled() -> Self {
        if wants_fullscreen_tui() {
            enter_fullscreen();
            Self { owned: true }
        } else {
            Self { owned: false }
        }
    }
}

impl Drop for FullScreenGuard {
    fn drop(&mut self) {
        if self.owned {
            leave_fullscreen();
        }
    }
}

/// Updates shared session metadata used by Top Bar, Sidebar, and LiveSpinner frames.
#[allow(clippy::too_many_arguments)]
pub fn update_meta(
    endpoint: &ModelEndpoint,
    access: AccessMode,
    phase: &AgentPhase,
    default_host: &str,
    quota_badge: &str,
    cwd: &str,
    session_name: &str,
    messages: &[ChatMessage],
) {
    if let Ok(mut m) = META_STORE.lock() {
        m.model_key = endpoint.key.clone();
        m.access_badge = clean_badge_label(access.badge());
        m.phase_badge = clean_badge_label(phase.badge());
        m.default_host = default_host.to_string();
        m.quota_badge = quota_badge.to_string();
        m.cwd = cwd.to_string();
        m.session_name = session_name.to_string();
        m.message_count = messages.len().saturating_sub(1);
        m.turn_count = messages.iter().skip(1).filter(|x| x.role == "user").count();
        m.last_messages = collect_viewport_messages(messages);
    }
}

/// Filters session history down to visible `user` and `assistant` messages (skipping `system`
/// and bulky `tool` payloads) so the full-screen viewport can scroll all the way back to Turn 1
/// without an arbitrary raw-message cutoff slicing off earlier turns.
pub fn collect_viewport_messages(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    const MAX_VISIBLE_CHAT_MESSAGES: usize = 1000;
    let visible: Vec<&ChatMessage> = messages
        .iter()
        .filter(|m| {
            (m.role == "user" || m.role == "assistant")
                && m.content.as_deref().is_some_and(|s| !s.trim().is_empty())
        })
        .collect();
    let skip = visible.len().saturating_sub(MAX_VISIBLE_CHAT_MESSAGES);
    visible[skip..].iter().map(|m| (*m).clone()).collect()
}

/// Appends streaming text (assistant markdown, thinking box, tool cards) to the live transcript.
pub fn push_live_stream(text: &str) {
    if text.is_empty() {
        return;
    }
    if let Ok(mut tr) = LIVE_TRANSCRIPT.lock() {
        for ch in text.chars() {
            if ch == '\r' {
                continue;
            }
            if ch == '\n' {
                let line = std::mem::take(&mut tr.partial);
                tr.push_ansi_line(line);
            } else {
                tr.partial.push(ch);
            }
        }
    }
}

/// Appends a raw assistant markdown delta to the ordered live transcript. It is rendered per
/// frame by [`render_live_markdown_lines`], i.e. the exact same path a committed assistant
/// message takes, so streaming and final output never drift apart.
pub fn push_live_markdown(delta: &str) {
    if delta.is_empty() {
        return;
    }
    if let Ok(mut tr) = LIVE_TRANSCRIPT.lock() {
        tr.push_markdown(delta);
    }
}

/// Clears the transient live stream buffer (called once the completed assistant turn is committed
/// into `messages` so there is no duplicate rendering).
pub fn clear_live_stream() {
    if let Ok(mut tr) = LIVE_TRANSCRIPT.lock() {
        tr.segments.clear();
        tr.partial.clear();
    }
    if let Ok(mut c) = LIVE_MD_CACHE.lock() {
        *c = None;
    }
}

/// Adds a system/slash-command notice visible in the main viewport (and as a floating toast
/// when short single-line feedback like theme/copy confirmations).
pub fn push_notice(text: &str) {
    let trimmed = text.trim();
    if !trimmed.contains('\n') && visible_width(trimmed) <= 64 {
        push_toast(trimmed);
        return;
    }
    if let Ok(mut tr) = LIVE_TRANSCRIPT.lock() {
        for line in text.lines() {
            tr.notices.push(line.to_string());
        }
        if tr.notices.len() > 80 {
            let drop_n = tr.notices.len() - 60;
            tr.notices.drain(0..drop_n);
        }
    }
}

pub fn clear_notices() {
    if let Ok(mut tr) = LIVE_TRANSCRIPT.lock() {
        tr.notices.clear();
    }
}

/// Parsed SGR mouse event (`\x1b[<btn;col;rowM` or `m`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SgrMouseEvent {
    /// Scroll wheel delta in lines (negative = up, positive = down).
    Wheel(i32),
    /// Left mouse button press at 1-based `(col, row)`. `plain` is true when no Shift/Alt/Ctrl modifier is held.
    LeftClick { col: usize, row: usize, plain: bool },
    /// Left mouse button drag motion at 1-based `(col, row)`.
    LeftDrag { col: usize, row: usize },
    /// Left mouse button release at 1-based `(col, row)`. `plain` is true when no modifier is held.
    LeftRelease { col: usize, row: usize, plain: bool },
    /// Other mouse events consumed silently.
    Other,
}

/// Parses an SGR mouse sequence (`\x1b[<btn;col;rowM` or `m`) at the start of `rem`.
pub fn parse_sgr_mouse_event(rem: &[u8]) -> Option<(usize, SgrMouseEvent)> {
    if !rem.starts_with(b"\x1b[<") {
        return None;
    }
    let mut i = 3usize;
    while i < rem.len() && i < 32 {
        let b = rem[i];
        if b == b'M' || b == b'm' {
            let body = std::str::from_utf8(&rem[3..i]).ok()?;
            let mut parts = body.split(';');
            let btn: u32 = parts.next()?.parse().ok()?;
            let col: usize = parts.next()?.parse().ok()?;
            let row: usize = parts.next()?.parse().ok()?;
            let consumed = i + 1;
            let plain = (btn & 28) == 0;
            let base_btn = btn & !28;
            let ev = match (base_btn, b) {
                (64, _) => SgrMouseEvent::Wheel(-3),
                (65, _) => SgrMouseEvent::Wheel(3),
                (0, b'M') => SgrMouseEvent::LeftClick { col, row, plain },
                (32, b'M') => SgrMouseEvent::LeftDrag { col, row },
                (0, b'm') | (32, b'm') => SgrMouseEvent::LeftRelease { col, row, plain },
                _ => SgrMouseEvent::Other,
            };
            return Some((consumed, ev));
        }
        if !(b.is_ascii_digit() || b == b';') {
            return None;
        }
        i += 1;
    }
    None
}

/// Maps a 1-based terminal `row` inside the chat viewport onto `SCROLL_OFFSET` (`max_off..=0`).
fn jump_scroll_to_viewport_row(row: usize) {
    let body_h = LAST_BODY_HEIGHT.load(Ordering::Relaxed).max(2);
    let max_off = MAX_SCROLL_OFFSET.load(Ordering::Relaxed);
    if max_off == 0 {
        SCROLL_OFFSET.store(0, Ordering::Relaxed);
        return;
    }
    // Chat body starts at 1-based row 3 (rows 1..=2 are the top bar).
    let rel = row.saturating_sub(3).min(body_h - 1);
    let frac = rel as f64 / (body_h - 1) as f64;
    // Top of track (rel = 0) => max_off; bottom of track (rel = body_h - 1) => 0.
    let target_off = ((1.0 - frac) * max_off as f64).round() as usize;
    SCROLL_OFFSET.store(target_off.min(max_off), Ordering::Relaxed);
}

fn in_terminal_multiplexer() -> bool {
    std::env::var_os("TMUX").is_some() || std::env::var_os("STY").is_some()
}

/// Handles click-to-jump and click-and-drag on the right-edge scrollbar.
/// Returns `true` if the event was consumed by the scrollbar (caller should redraw).
pub fn handle_scrollbar_mouse(ev: SgrMouseEvent) -> bool {
    let sb_col = SCROLLBAR_COL.load(Ordering::Relaxed);
    let body_h = LAST_BODY_HEIGHT.load(Ordering::Relaxed);
    match ev {
        SgrMouseEvent::LeftClick { col, row, .. } => {
            if sb_col > 0
                && col >= sb_col.saturating_sub(1)
                && col <= sb_col + 1
                && row >= 3
                && row < 3 + body_h
            {
                SCROLLBAR_DRAGGING.store(true, Ordering::Relaxed);
                jump_scroll_to_viewport_row(row);
                return true;
            }
            false
        }
        SgrMouseEvent::LeftDrag { row, .. } => {
            if SCROLLBAR_DRAGGING.load(Ordering::Relaxed) {
                jump_scroll_to_viewport_row(row);
                return true;
            }
            false
        }
        SgrMouseEvent::LeftRelease { .. } => SCROLLBAR_DRAGGING.swap(false, Ordering::Relaxed),
        _ => false,
    }
}

/// Scans a single rendered ANSI row for OSC 8 hyperlinks (`\x1b]8;params;url\x07...\x1b]8;;\x07`)
/// and returns `(col_start_1based, col_end_1based, url)` spans in terminal cells.
fn extract_osc8_links_in_row(line: &str) -> Vec<(usize, usize, String)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut col = 1usize;
    let mut active_url: Option<(usize, String)> = None;
    let mut out = Vec::new();
    while i < len {
        if bytes[i] == 0x1b && i + 1 < len {
            if bytes[i + 1] == b'[' {
                let csi_start = i + 2;
                i += 2;
                while i < len && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < len {
                    if bytes[i] == b'G' {
                        if let Ok(param) = std::str::from_utf8(&bytes[csi_start..i]) {
                            let target = param.trim().parse::<usize>().unwrap_or(1).max(1);
                            col = target;
                        }
                    }
                    i += 1;
                }
                continue;
            } else if matches!(bytes[i + 1], b']' | b'_' | b'P' | b'^' | b'X') {
                let is_osc = bytes[i + 1] == b']';
                let osc_start = i + 2;
                i += 2;
                let mut osc_end = i;
                while i < len {
                    if bytes[i] == 0x07 {
                        osc_end = i;
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < len && bytes[i + 1] == b'\\' {
                        osc_end = i;
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                if is_osc {
                    if let Ok(osc) = std::str::from_utf8(&bytes[osc_start..osc_end]) {
                        if let Some(rest) = osc.strip_prefix("8;") {
                            if let Some((_, url)) = rest.split_once(';') {
                                if url.is_empty() {
                                    if let Some((start_col, u)) = active_url.take() {
                                        if col > start_col {
                                            out.push((start_col, col - 1, u));
                                        }
                                    }
                                } else {
                                    active_url = Some((col, url.to_string()));
                                }
                            }
                        }
                    }
                }
                continue;
            }
        }
        if let Some(ch) = line[i..].chars().next() {
            let w = char_display_width(ch);
            col += w;
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    if let Some((start_col, u)) = active_url {
        if col > start_col {
            out.push((start_col, col - 1, u));
        }
    }
    out
}

fn char_display_width(ch: char) -> usize {
    if ch.is_control() {
        return 0;
    }
    if ch.is_ascii() {
        return 1;
    }
    let mut buf = [0u8; 4];
    visible_width(ch.encode_utf8(&mut buf))
}

fn is_safe_direct_open_url(url: &str) -> bool {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("file://"))
    {
        return false;
    }
    if trimmed.len() > 4096 || trimmed.starts_with('-') {
        return false;
    }
    !trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '<' | '>'))
}

fn spawn_open_url(url: &str) -> bool {
    let trimmed = url.trim();
    if !is_safe_direct_open_url(trimmed) {
        return false;
    }
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(trimmed);
        c
    };
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(trimmed);
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return false;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        if let Ok(mut child) = cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return true;
        }
        false
    }
}

/// Strips ANSI CSI/OSC sequences from a rendered row and returns `(1based_col, char, width)` cells.
fn visible_cells_in_row(line: &str) -> Vec<(usize, char, usize)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut col = 1usize;
    let mut out = Vec::new();
    while i < len {
        if bytes[i] == 0x1b && i + 1 < len {
            if bytes[i + 1] == b'[' {
                let csi_start = i + 2;
                i += 2;
                while i < len && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < len {
                    if bytes[i] == b'G' {
                        if let Ok(param) = std::str::from_utf8(&bytes[csi_start..i]) {
                            let target = param.trim().parse::<usize>().unwrap_or(1).max(1);
                            while col < target {
                                out.push((col, ' ', 1));
                                col += 1;
                            }
                        }
                    }
                    i += 1;
                }
                continue;
            } else if matches!(bytes[i + 1], b']' | b'_' | b'P' | b'^' | b'X') {
                i += 2;
                while i < len {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < len && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
        }
        if let Some(ch) = line[i..].chars().next() {
            let w = char_display_width(ch);
            if w > 0 {
                out.push((col, ch, w));
                col += w;
            } else if !ch.is_control() && !out.is_empty() {
                // Keep zero-width combining marks, ZWJ, and variation selectors attached
                // to the previous cell so copied text preserves diacritics and emoji.
                out.push((col.saturating_sub(1).max(1), ch, 0));
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn normalize_selection(a: (usize, usize), b: (usize, usize)) -> ((usize, usize), (usize, usize)) {
    // Compare by (row, col)
    if (a.1, a.0) <= (b.1, b.0) {
        (a, b)
    } else {
        (b, a)
    }
}

/// Extracts plain text covered by a 1-based `(col, row)` selection over `rows` (where `rows[0]` is row 3).
fn extract_selected_text(rows: &[String], anchor: (usize, usize), focus: (usize, usize)) -> String {
    let ((sc, sr), (ec, er)) = normalize_selection(anchor, focus);
    let mut lines_out: Vec<String> = Vec::new();
    for term_row in sr..=er {
        if term_row < 3 {
            continue;
        }
        let idx = term_row - 3;
        let Some(ansi_line) = rows.get(idx) else {
            continue;
        };
        let col_lo = if term_row == sr { sc } else { 1 };
        let col_hi = if term_row == er { ec } else { usize::MAX };
        let mut s = String::new();
        for (c, ch, _w) in visible_cells_in_row(ansi_line) {
            if c >= col_lo && c <= col_hi {
                s.push(ch);
            }
        }
        lines_out.push(s.trim_end().to_string());
    }
    lines_out.join("\n").trim_end_matches('\n').to_string()
}

/// Highlights selected columns `[col_lo..=col_hi]` on a single rendered ANSI row using reverse video.
fn highlight_row_selection(line: &str, col_lo: usize, col_hi: usize) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut col = 1usize;
    let mut in_hl = false;
    let mut out = String::with_capacity(line.len() + 16);
    while i < len {
        if bytes[i] == 0x1b && i + 1 < len {
            let esc_start = i;
            if bytes[i + 1] == b'[' {
                let csi_start = i + 2;
                i += 2;
                while i < len && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < len {
                    if bytes[i] == b'G' {
                        if let Ok(param) = std::str::from_utf8(&bytes[csi_start..i]) {
                            col = param.trim().parse::<usize>().unwrap_or(1).max(1);
                        }
                    }
                    i += 1;
                }
                out.push_str(&line[esc_start..i]);
                if in_hl {
                    out.push_str("\x1b[7m");
                }
                continue;
            } else if matches!(bytes[i + 1], b']' | b'_' | b'P' | b'^' | b'X') {
                i += 2;
                while i < len {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < len && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                out.push_str(&line[esc_start..i]);
                continue;
            } else {
                // 2-byte escape sequence (e.g. DECSC `\x1b7`, DECRC `\x1b8`).
                i += 2;
                out.push_str(&line[esc_start..i]);
                continue;
            }
        }
        if let Some(ch) = line[i..].chars().next() {
            let w = char_display_width(ch);
            let want_hl = w > 0 && col >= col_lo && col <= col_hi;
            if want_hl && !in_hl {
                out.push_str("\x1b[7m");
                in_hl = true;
            } else if !want_hl && in_hl {
                out.push_str("\x1b[27m");
                in_hl = false;
            }
            out.push(ch);
            col += w;
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    if in_hl {
        out.push_str("\x1b[27m");
    }
    out
}

/// Handles viewport mouse interactions (OpenCode `features/selection.rs` + `features/links.rs` +
/// narrow overlay scrim):
/// - Clicking outside a narrow-screen overlay sidebar closes it.
/// - Plain left-drag inside the chat body highlights text and auto-copies on release.
/// - Plain left-press + release on the exact same cell with no drag opens an OSC 8 link if present.
/// - Modified clicks (`Shift+Cmd+Click`, `Shift+Drag`) are ignored so Ghostty handles them natively.
///
/// Returns `true` if the screen should redraw.
pub fn handle_viewport_mouse(ev: SgrMouseEvent) -> bool {
    let geom = ViewGeom::load();
    let in_body = |col: usize, row: usize| geom.in_body(col, row);

    match ev {
        SgrMouseEvent::LeftClick { col, row, plain } => {
            DRAG_EDGE.store(0, Ordering::Relaxed);
            // If narrow-screen overlay sidebar is open and user clicks on the left scrim, close it.
            let ov_start = SIDEBAR_OVERLAY_START_COL.load(Ordering::Relaxed);
            if SIDEBAR_OVERLAY.load(Ordering::Relaxed) && ov_start > 0 && row >= 3 && col < ov_start
            {
                close_sidebar_overlay();
                return true;
            }
            if !plain || !in_body(col, row) {
                if let Ok(mut p) = PRESSED_CELL.lock() {
                    *p = None;
                }
                return clear_viewport_selection();
            }
            if let Ok(mut p) = PRESSED_CELL.lock() {
                *p = Some((col, row));
            }
            if let Ok(mut sel) = VIEWPORT_SELECTION.lock() {
                let at = (col, geom.content_row(row));
                *sel = Some(ViewportSelection {
                    anchor: at,
                    focus: at,
                    dragging: true,
                    width: geom.text_w,
                });
            }
            false
        }
        SgrMouseEvent::LeftDrag { col, row } => {
            if let Ok(mut p) = PRESSED_CELL.lock() {
                *p = None;
            }
            let edge = geom.edge(row);
            DRAG_EDGE.store(edge, Ordering::Relaxed);
            if let Ok(mut sel) = VIEWPORT_SELECTION.lock() {
                if let Some(s) = sel.as_mut() {
                    if s.dragging {
                        let focus = if edge < 0 {
                            (1, geom.edge_row(edge))
                        } else if edge > 0 {
                            (geom.text_w.max(1), geom.edge_row(edge))
                        } else {
                            let (c, r) = geom.clamp(col, row);
                            (c, geom.content_row(r))
                        };
                        if s.focus != focus {
                            s.focus = focus;
                            return true;
                        }
                    }
                }
            }
            false
        }
        SgrMouseEvent::LeftRelease { col, row, plain } => {
            DRAG_EDGE.store(0, Ordering::Relaxed);
            let pressed = PRESSED_CELL.lock().ok().and_then(|mut p| p.take());
            let finished = VIEWPORT_SELECTION.lock().ok().and_then(|mut s| s.take());
            if let Some(sel) = finished {
                if sel.anchor != sel.focus && sel.width == geom.text_w {
                    let copied = LAST_ALL_LINES
                        .lock()
                        .ok()
                        .map(|lines| extract_selected_text(&lines, sel.anchor, sel.focus))
                        .unwrap_or_default();
                    if !copied.trim().is_empty() {
                        let char_count = copied.chars().count();
                        match crate::clipboard::copy_to_clipboard(&copied) {
                            Ok(()) => push_toast(&format!(
                                "📋 {} ({})",
                                crate::config::tr_en("Panoya kopyalandı", "Copied to clipboard"),
                                char_count
                            )),
                            Err(_) => push_toast(crate::config::tr_en(
                                "⚠ Pano erişimi başarısız",
                                "⚠ Clipboard write failed",
                            )),
                        }
                    }
                    return true;
                }
            }
            // OpenCode `features/links.rs`: unmodified press + release on the exact same cell
            // with no drag/selection opens the OSC 8 hyperlink at that cell.
            if plain && pressed == Some((col, row)) && in_body(col, row) {
                let url = LAST_VIEWPORT_ANSI_ROWS.lock().ok().and_then(|rows| {
                    let line = rows.get(row - 3)?;
                    extract_osc8_links_in_row(line)
                        .into_iter()
                        .find(|(c0, c1, _)| col >= *c0 && col <= *c1)
                        .map(|(_, _, u)| u)
                });
                if let Some(u) = url {
                    if spawn_open_url(&u) {
                        let short: String = u.chars().take(48).collect();
                        push_toast(&format!("🔗 {}", short));
                        return true;
                    }
                }
            }
            false
        }
        _ => false,
    }
}

/// Keeps the view scrolling while a selection drag is held above or below the chat viewport.
/// Terminals report motion only when the pointer changes cell, so a still pointer would otherwise
/// stall at the edge. Called from the input loops; returns `true` when the screen needs a redraw.
pub fn autoscroll_tick() -> bool {
    let edge = DRAG_EDGE.load(Ordering::Relaxed);
    if edge == 0 {
        return false;
    }
    let dragging = VIEWPORT_SELECTION
        .lock()
        .ok()
        .is_some_and(|s| s.is_some_and(|s| s.dragging));
    if !dragging {
        DRAG_EDGE.store(0, Ordering::Relaxed);
        return false;
    }
    let before = SCROLL_OFFSET.load(Ordering::Relaxed);
    if edge < 0 {
        scroll_up(AUTOSCROLL_STEP);
    } else {
        scroll_down(AUTOSCROLL_STEP);
    }
    let after = SCROLL_OFFSET.load(Ordering::Relaxed);
    if after == before {
        return false;
    }
    let mut geom = ViewGeom::load();
    geom.start = start_after_scroll(geom.start, before, after);
    VIEWPORT_START.store(geom.start, Ordering::Relaxed);
    if let Ok(mut sel) = VIEWPORT_SELECTION.lock() {
        if let Some(s) = sel.as_mut() {
            s.focus = (
                if edge < 0 { 1 } else { geom.text_w.max(1) },
                geom.edge_row(edge),
            );
        }
    }
    true
}

/// Parses an SGR mouse wheel sequence (`\x1b[<btn;col;rowM` or `m`) at the start of `rem`.
/// Returns `Some((consumed_bytes, delta_lines))` where negative = scroll up, positive = scroll down.
pub fn parse_sgr_mouse_wheel(rem: &[u8]) -> Option<(usize, i32)> {
    parse_sgr_mouse_event(rem).map(|(consumed, ev)| match ev {
        SgrMouseEvent::Wheel(d) => (consumed, d),
        _ => (consumed, 0),
    })
}

fn cached_git_diff_files(cwd: &str) -> Vec<(String, usize, usize)> {
    if cwd.is_empty() {
        return Vec::new();
    }
    if let Ok(guard) = GIT_DIFF_CACHE.lock() {
        if let Some((c, ts, files)) = &*guard {
            if c == cwd && ts.elapsed() < Duration::from_secs(5) {
                return files.clone();
            }
        }
    }
    let files = Command::new("git")
        .args(["-C", cwd, "diff", "--numstat", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|line| {
                    let mut parts = line.split('\t');
                    let add: usize = parts.next()?.parse().unwrap_or(0);
                    let del: usize = parts.next()?.parse().unwrap_or(0);
                    let path = parts.next()?.trim();
                    if path.is_empty() {
                        return None;
                    }
                    let short = std::path::Path::new(path)
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.to_string());
                    Some((short, add, del))
                })
                .take(5)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if let Ok(mut guard) = GIT_DIFF_CACHE.lock() {
        *guard = Some((cwd.to_string(), Instant::now(), files.clone()));
    }
    files
}

fn cached_git_info(cwd: &str) -> (String, usize) {
    if cwd.is_empty() {
        return (String::new(), 0);
    }
    if let Ok(guard) = GIT_INFO_CACHE.lock() {
        if let Some((c, ts, br, dirty)) = &*guard {
            if c == cwd && ts.elapsed() < Duration::from_secs(5) {
                return (br.clone(), *dirty);
            }
        }
    }
    let branch = Command::new("git")
        .args(["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let dirty = if branch.is_empty() {
        0
    } else {
        Command::new("git")
            .args(["-C", cwd, "status", "--porcelain"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .count()
            })
            .unwrap_or(0)
    };
    if let Ok(mut guard) = GIT_INFO_CACHE.lock() {
        *guard = Some((cwd.to_string(), Instant::now(), branch.clone(), dirty));
    }
    (branch, dirty)
}

/// Applies a TrueColor horizontal gradient across `text` using the active theme's brand RGB pair.
fn gradient_text(text: &str) -> String {
    let t = theme();
    if t.is_no_color() {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let (r0, g0, b0) = t.brand_rgb;
    let (r1, g1, b1) = t.brand_end_rgb;
    let denom = chars.len().saturating_sub(1).max(1) as f32;
    let mut out = String::with_capacity(text.len() * 20);
    for (i, ch) in chars.iter().enumerate() {
        let f = i as f32 / denom;
        let r = (r0 as f32 + (r1 as f32 - r0 as f32) * f).round() as u8;
        let g = (g0 as f32 + (g1 as f32 - g0 as f32) * f).round() as u8;
        let b = (b0 as f32 + (b1 as f32 - b0 as f32) * f).round() as u8;
        out.push_str(&t.rgb_fg(r, g, b));
        out.push(*ch);
    }
    out
}

/// Pads or truncates an ANSI-styled line to exact visible width `width`, preserving optional `bg`.
fn fit_width(line: &str, width: usize, bg: &str) -> String {
    if width == 0 {
        return String::new();
    }
    let (clipped, vw) = truncate_ansi_to_width(line, width);
    let pad = width.saturating_sub(vw);
    if bg.is_empty() {
        format!("{}{}{}", clipped, RESET, " ".repeat(pad))
    } else {
        // Re-apply bg after any mid-line reset (`\x1b[0m` or short `\x1b[m`) so surfaces stay solid.
        let bg_reset_0 = format!("\x1b[0m{}", bg);
        let bg_reset_s = format!("\x1b[m{}", bg);
        let patched = clipped
            .replace("\x1b[0m", &bg_reset_0)
            .replace("\x1b[m", &bg_reset_s);
        format!("{}{}{}{}", bg, patched, " ".repeat(pad), RESET)
    }
}

/// Same as `fit_width`, plus emits `\x1b[K` with `bg` active at the end of the line so
/// terminal-rendered right edges stay 100% flush even if a font renders a glyph 1 cell narrower.
fn fit_width_eol(line: &str, width: usize, bg: &str) -> String {
    if bg.is_empty() {
        return fit_width(line, width, "");
    }
    if width == 0 {
        return String::new();
    }
    let (clipped, vw) = truncate_ansi_to_width(line, width);
    let pad = width.saturating_sub(vw);
    let bg_reset_0 = format!("\x1b[0m{}", bg);
    let bg_reset_s = format!("\x1b[m{}", bg);
    let patched = clipped
        .replace("\x1b[0m", &bg_reset_0)
        .replace("\x1b[m", &bg_reset_s);
    format!("{}{}{}\x1b[K{}", bg, patched, " ".repeat(pad), RESET)
}

/// Wraps a single ANSI-styled line into one or more lines of at most `max_w` display columns,
/// preferring word boundaries (spaces) and preserving active SGR/OSC8 state across wrap lines.
pub fn wrap_ansi_line(line: &str, max_w: usize) -> Vec<String> {
    let max_w = max_w.max(8);
    if visible_width(line) <= max_w {
        return vec![line.to_string()];
    }
    // OMP-style hanging indent: detect leading bullet/list/quote prefix so wrapped continuation
    // lines align cleanly under the text instead of hugging column 0.
    let hang_indent_w = {
        let stripped = crate::hud::toolcard::sanitize(line);
        let lead_spaces = stripped.chars().take_while(|&c| c == ' ').count();
        let rest = &stripped[lead_spaces..];
        if rest.starts_with("• ") || rest.starts_with("- ") || rest.starts_with("* ") {
            (lead_spaces + 2).min(max_w / 3)
        } else if let Some(dot_pos) = rest.find(". ") {
            if dot_pos > 0 && dot_pos <= 3 && rest[..dot_pos].chars().all(|c| c.is_ascii_digit()) {
                (lead_spaces + dot_pos + 2).min(max_w / 3)
            } else {
                0
            }
        } else {
            0
        }
    };
    let hang_pad = " ".repeat(hang_indent_w);
    let mut result: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    let mut active_sgr = String::new();
    // Tracks the last visible space inside `cur`: `(byte_idx_of_space, visible_width_before_space)`.
    let mut last_space: Option<(usize, usize)> = None;
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let start = i;
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(b'@'..=b'~').contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if i < bytes.len() && matches!(bytes[i], b']' | b'_' | b'P' | b'^' | b'X') {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            let seq = &line[start..i];
            cur.push_str(seq);
            if seq == "\x1b[0m" || seq == "\x1b[m" {
                active_sgr.clear();
            } else if seq.starts_with("\x1b[") && seq.ends_with('m') {
                active_sgr.push_str(seq);
            }
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        let ch_w = crate::ansi::char_display_width(ch);
        if cur_w + ch_w > max_w && cur_w > 0 {
            if ch == ' ' {
                // Break cleanly right at this space without carrying it to the next line.
                let (osc, sgr) = trailing_ansi_state(&cur);
                if osc.is_some() {
                    cur.push_str("\x1b]8;;\x07");
                }
                cur.push_str(RESET);
                result.push(std::mem::take(&mut cur));
                if let Some(o) = &osc {
                    cur.push_str(o);
                }
                if !sgr.is_empty() {
                    cur.push_str(&sgr);
                } else if !active_sgr.is_empty() {
                    cur.push_str(&active_sgr);
                }
                if hang_indent_w > 0 {
                    cur.push_str(&hang_pad);
                }
                cur_w = hang_indent_w;
                last_space = None;
                i += ch_len;
                continue;
            }
            if let Some((sp_byte, sp_w)) = last_space {
                if sp_w >= max_w / 4 {
                    let head = cur[..sp_byte].to_string();
                    let carry = cur[sp_byte + 1..].to_string();
                    let (osc, sgr) = trailing_ansi_state(&head);
                    let mut closed_head = head;
                    if osc.is_some() {
                        closed_head.push_str("\x1b]8;;\x07");
                    }
                    closed_head.push_str(RESET);
                    result.push(closed_head);

                    let mut next_cur = String::new();
                    if let Some(o) = &osc {
                        next_cur.push_str(o);
                    }
                    if !sgr.is_empty() {
                        next_cur.push_str(&sgr);
                    } else if !active_sgr.is_empty() {
                        next_cur.push_str(&active_sgr);
                    }
                    if hang_indent_w > 0 {
                        next_cur.push_str(&hang_pad);
                    }
                    next_cur.push_str(&carry);
                    cur_w = hang_indent_w + visible_width(&carry);
                    cur = next_cur;
                    last_space = None;
                    if cur_w + ch_w <= max_w {
                        cur.push(ch);
                        cur_w += ch_w;
                        i += ch_len;
                        continue;
                    }
                }
            }
            let (osc, sgr) = trailing_ansi_state(&cur);
            if osc.is_some() {
                cur.push_str("\x1b]8;;\x07");
            }
            cur.push_str(RESET);
            result.push(std::mem::take(&mut cur));
            if let Some(o) = &osc {
                cur.push_str(o);
            }
            if !sgr.is_empty() {
                cur.push_str(&sgr);
            } else if !active_sgr.is_empty() {
                cur.push_str(&active_sgr);
            }
            if hang_indent_w > 0 {
                cur.push_str(&hang_pad);
            }
            cur_w = hang_indent_w;
            last_space = None;
        }
        if ch == ' ' {
            last_space = Some((cur.len(), cur_w));
        }
        cur.push(ch);
        cur_w += ch_w;
        i += ch_len;
    }
    if !cur.is_empty() || result.is_empty() {
        result.push(cur);
    }
    result
}

/// Builds the 2-row fixed Top Command Bar.
fn build_top_bar(
    meta: &FullScreenMeta,
    cols: usize,
    scroll_off: usize,
    sidebar_open: bool,
) -> Vec<String> {
    let t = theme();
    let (branch, dirty) = cached_git_info(&meta.cwd);
    let dir_name = std::path::Path::new(&meta.cwd)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "~".to_string());

    let brand_label = format!("◆ {}", agent_display_name().to_uppercase());
    let brand = format!("{}{}{}", BOLD, gradient_text(&brand_label), RESET);
    let project_seg = if branch.is_empty() {
        format!(" {}{}{}", t.muted, dir_name, RESET)
    } else if dirty > 0 {
        format!(
            " {}{}{} {}⎇ {}{} {}*{} {}",
            t.text, dir_name, RESET, t.accent_soft, branch, RESET, t.warning, dirty, RESET
        )
    } else {
        format!(
            " {}{}{} {}⎇ {}{}",
            t.text, dir_name, RESET, t.accent_soft, branch, RESET
        )
    };

    let left = format!(" {} {}│{}", brand.trim(), t.subtle, project_seg);

    // Top bar shows ONLY identity (brand + workspace/git) and active model + sidebar toggle.
    // All live telemetry (mode, phase, context usage, speed, tasks, hotkeys) lives exclusively
    // in the single bottom OMP status footer — zero duplication across the screen.
    let max_model_w = if cols >= 90 { 32 } else { 20 };
    let model_short = if meta.model_key.chars().count() > max_model_w {
        let head: String = meta
            .model_key
            .chars()
            .take(max_model_w.saturating_sub(1))
            .collect();
        format!("{}…", head)
    } else {
        meta.model_key.clone()
    };
    let sb_hint = if sidebar_open { "◧" } else { "▢" };
    let right = format!(
        "{} {}{} {}│ {}{} {} ",
        t.pill_bg, t.accent, model_short, t.subtle, t.muted, sb_hint, RESET
    );

    let left_w = visible_width(&left);
    let right_w = visible_width(&right);
    let row1 = if left_w + right_w + 2 <= cols {
        let gap = cols - left_w - right_w;
        fit_width_eol(
            &format!("{}{}{}", left, " ".repeat(gap), right),
            cols,
            t.header_bg,
        )
    } else {
        let avail_left = cols.saturating_sub(right_w + 1);
        let (l_clip, l_w) = truncate_ansi_to_width(&left, avail_left);
        let gap = cols.saturating_sub(l_w + right_w);
        fit_width_eol(
            &format!("{}{}{}", l_clip, " ".repeat(gap), right),
            cols,
            t.header_bg,
        )
    };

    let row2 = if scroll_off > 0 {
        let pill = format!(
            " {}↑ +{} satır yukarıda · End: en alta in{} ",
            t.warning, scroll_off, RESET
        );
        let pw = visible_width(&pill);
        let rule_w = cols.saturating_sub(pw + 2);
        format!(
            "{}{}{}{}{}──{}",
            t.border,
            "─".repeat(rule_w),
            RESET,
            pill,
            t.border,
            RESET
        )
    } else {
        format!("{}{}{}", t.border, "─".repeat(cols), RESET)
    };

    vec![row1, row2]
}

/// Compact 1-row telemetry strip shown automatically beneath the Top Bar whenever the right
/// sidebar is hidden (`cols < SIDEBAR_MIN_COLS` or toggled off with `Ctrl+B`), preserving
/// token counts, host, active tasks progress, and mode·phase on small screens.
#[cfg(test)]
pub(crate) fn build_compact_telemetry_bar(meta: &FullScreenMeta, cols: usize) -> String {
    let t = theme();
    let used = USED_CONTEXT_TOKENS.load(Ordering::Relaxed);
    let max = MAX_CONTEXT_TOKENS.load(Ordering::Relaxed).max(1);
    let sep = format!(" {}·{} ", t.subtle, RESET);

    let mut segs: Vec<String> = Vec::new();
    segs.push(format!(
        "{}{}/{}{}",
        t.text,
        format_token_short(used),
        format_token_short(max),
        RESET
    ));
    if !meta.default_host.is_empty() {
        segs.push(format!(
            "{}host:{} {}{}{}",
            t.muted, RESET, t.accent, meta.default_host, RESET
        ));
    }
    let tasks = crate::list_live_tasks();
    if !tasks.is_empty() {
        let done_n = tasks
            .iter()
            .filter(|x| x.status == crate::LiveTaskStatus::Done)
            .count();
        segs.push(format!(
            "{}▸ {}/{} görev{}",
            t.success,
            done_n,
            tasks.len(),
            RESET
        ));
    }
    if cols < 90 && !meta.access_badge.is_empty() {
        segs.push(format!(
            "{}{}{}·{}{}{}",
            t.muted, meta.access_badge, t.subtle, t.accent_soft, meta.phase_badge, RESET
        ));
    }
    if !meta.quota_badge.trim().is_empty() && cols >= 64 {
        let q_clean = crate::hud::toolcard::sanitize(&meta.quota_badge);
        let q_trim = q_clean.trim();
        let is_generic_fallback = q_trim.contains("BYOK")
            || q_trim.contains("Yerel Hazır")
            || q_trim.contains("Local Ready");
        if !is_generic_fallback {
            let (q_clip, _) = crate::ansi::truncate_ansi_to_width_ellipsis(q_trim, 26);
            segs.push(format!("{}{}{}", t.muted, q_clip, RESET));
        }
    }
    if cols >= 58 {
        if let Ok(hist) = SPEED_HISTORY.lock() {
            if !hist.is_empty() {
                let speeds: Vec<f64> = hist.iter().map(|(s, _)| *s).collect();
                let last_s = speeds.last().copied().unwrap_or(0.0);
                let spark = render_sparkline(&speeds[speeds.len().saturating_sub(6)..]);
                segs.push(format!(
                    "{}{}{} {}{:.0} t/s{}",
                    t.accent, spark, RESET, t.muted, last_s, RESET
                ));
            }
        }
    }

    let joined = format!(" {}", segs.join(&sep));
    fit_width(&joined, cols, t.sidebar_bg)
}

/// Builds a TrueColor horizontal progress bar (`width` cells).
fn progress_bar(pct: f64, width: usize) -> String {
    let t = theme();
    let clamped = pct.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    let empty = width.saturating_sub(filled);
    let bar_col = if clamped >= 85.0 {
        t.error
    } else if clamped >= 65.0 {
        t.warning
    } else {
        t.accent
    };
    format!(
        "{}{}{}{}{}",
        bar_col,
        "━".repeat(filled),
        t.border,
        "─".repeat(empty),
        RESET
    )
}

/// Builds the collapsible right telemetry sidebar (`SIDEBAR_WIDTH` columns × `body_rows` rows).
fn build_sidebar(meta: &FullScreenMeta, body_rows: usize, width: usize) -> Vec<String> {
    let t = theme();
    let inner = width.saturating_sub(2).max(10);
    let mut lines: Vec<String> = Vec::with_capacity(body_rows);

    let push_section = |out: &mut Vec<String>, title: &str| {
        out.push(format!(
            " {}{}{}{} {}{}{}",
            BOLD,
            t.accent_soft,
            title,
            RESET,
            t.border,
            "─".repeat(inner.saturating_sub(title.len() + 2)),
            RESET
        ));
    };

    // 1. CONTEXT & TELEMETRY
    lines.push(String::new());
    push_section(&mut lines, "CONTEXT");
    let used = USED_CONTEXT_TOKENS.load(Ordering::Relaxed);
    let max = MAX_CONTEXT_TOKENS.load(Ordering::Relaxed).max(1);
    let pct = (used as f64 / max as f64) * 100.0;
    let bar_w = inner.saturating_sub(7).max(8);
    lines.push(format!(
        " {} {}{:>3.0}%{}",
        progress_bar(pct, bar_w),
        t.text,
        pct.clamp(0.0, 100.0),
        RESET
    ));
    lines.push(format!(
        " {}Tokens:{} {}{} / {}{}",
        t.muted,
        RESET,
        t.text,
        format_token_short(used),
        format_token_short(max),
        RESET
    ));
    lines.push(format!(
        " {}Host:{}   {}{}{}",
        t.muted, RESET, t.accent, meta.default_host, RESET
    ));
    if !meta.quota_badge.trim().is_empty() {
        let q_clean = crate::hud::toolcard::sanitize(&meta.quota_badge);
        let q_trim = q_clean.trim();
        let is_generic_fallback = q_trim.contains("BYOK")
            || q_trim.contains("Yerel Hazır")
            || q_trim.contains("Local Ready");
        if !is_generic_fallback {
            let (q_clip, _) =
                crate::ansi::truncate_ansi_to_width_ellipsis(q_trim, inner.saturating_sub(1));
            lines.push(format!(" {}{}{}", t.muted, q_clip, RESET));
        }
    }
    if let Ok(hist) = SPEED_HISTORY.lock() {
        if !hist.is_empty() {
            let speeds: Vec<f64> = hist.iter().map(|(s, _)| *s).collect();
            let last_s = speeds.last().copied().unwrap_or(0.0);
            let spark = render_sparkline(&speeds);
            lines.push(format!(
                " {}Hız:{}    {}{}{} {}{:.0} t/s{}",
                t.muted, RESET, t.accent, spark, RESET, t.text, last_s, RESET
            ));
        }
    }

    // 2. LIVE TASKS (TODO)
    lines.push(String::new());
    push_section(&mut lines, "TASKS");
    let tasks = crate::list_live_tasks();
    if tasks.is_empty() {
        lines.push(format!(" {}○ Aktif görev yok{}", t.subtle, RESET));
    } else {
        let done_n = tasks
            .iter()
            .filter(|x| x.status == crate::LiveTaskStatus::Done)
            .count();
        lines.push(format!(
            " {}İlerleme:{} {}{}/{}{}",
            t.muted,
            RESET,
            t.success,
            done_n,
            tasks.len(),
            RESET
        ));
        for task in tasks.iter().take(6) {
            let (glyph, col) = match task.status {
                crate::LiveTaskStatus::Done => ("✓", t.success),
                crate::LiveTaskStatus::InProgress => ("▸", t.accent),
                crate::LiveTaskStatus::Pending => ("○", t.subtle),
            };
            let (title_clip, _) = truncate_ansi_to_width(&task.title, inner.saturating_sub(4));
            lines.push(format!(
                " {}{}{} {}{}{}",
                col, glyph, RESET, t.text, title_clip, RESET
            ));
        }
    }

    // 3. WORKSPACE & SESSION
    lines.push(String::new());
    push_section(&mut lines, "SESSION");
    let (branch, dirty) = cached_git_info(&meta.cwd);
    if !branch.is_empty() {
        let dirty_tag = if dirty > 0 {
            format!(" {}({} mod){}", t.warning, dirty, RESET)
        } else {
            format!(" {}✓{}", t.success, RESET)
        };
        lines.push(format!(
            " {}Git:{}    {}{}{}{}",
            t.muted, RESET, t.accent_soft, branch, RESET, dirty_tag
        ));
    }
    lines.push(format!(
        " {}Tur:{}    {}{}{} · {} msg",
        t.muted, RESET, t.text, meta.turn_count, RESET, meta.message_count
    ));
    lines.push(format!(
        " {}Tema:{}   {}{}{}",
        t.muted,
        RESET,
        t.accent,
        t.variant.as_str(),
        RESET
    ));

    // 3b. LIVE GIT CHANGES RADAR (when modified files exist and vertical space permits)
    let diff_files = cached_git_diff_files(&meta.cwd);
    if !diff_files.is_empty() && body_rows > lines.len() + diff_files.len().min(4) + 3 {
        lines.push(String::new());
        push_section(&mut lines, "CHANGES");
        for (fname, add, del) in diff_files.iter().take(4) {
            let stat = format!(" {}+{} {}-{}{}", t.success, add, t.error, del, RESET);
            let stat_w = visible_width(&stat);
            let name_avail = inner.saturating_sub(stat_w + 3).max(6);
            let (name_clip, _) = truncate_ansi_to_width(fname, name_avail);
            lines.push(format!(
                " {}M{} {}{}{}{}",
                t.warning, RESET, t.text, name_clip, RESET, stat
            ));
        }
    }

    // 4. KEYBINDINGS
    if body_rows > lines.len() + 7 {
        lines.push(String::new());
        push_section(&mut lines, "KEYS");
        let keys = [
            ("Ctrl+P", "Komut paleti"),
            ("Ctrl+B", "Yan panel"),
            ("Ctrl+G", "Harici editör"),
            ("Ctrl+T", "Kart özet"),
            ("PgUp/Dn", "Kaydır"),
            ("Sürükle", "Seç & Kopyala"),
        ];
        for (k, desc) in keys {
            lines.push(format!(
                " {}{:<8}{} {}{}{}",
                t.accent, k, RESET, t.muted, desc, RESET
            ));
        }
    }

    // Pad or trim to exact `body_rows` with solid sidebar surface flushed to EOL (`\x1b[K`).
    let mut fitted = Vec::with_capacity(body_rows);
    for r in 0..body_rows {
        let raw = lines.get(r).map(String::as_str).unwrap_or("");
        fitted.push(fit_width_eol(raw, width, t.sidebar_bg));
    }
    fitted
}

/// Builds the centered, responsive Bento Welcome Canvas when the session has no chat turns yet.
fn build_welcome_canvas(meta: &FullScreenMeta, main_w: usize, body_rows: usize) -> Vec<String> {
    let t = theme();
    let mut content: Vec<String> = Vec::new();

    // Minimalist geometric header — honours custom `agentName` (set via `/name`).
    let agent_name = agent_display_name();
    let spaced_brand: String = agent_name
        .to_uppercase()
        .chars()
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    let title_colored = format!("{}{}", BOLD, gradient_text(&format!("◆  {}", spaced_brand)));
    let update_suffix = match crate::update::current_auto_update_banner() {
        Some(b) => match b.phase {
            crate::update::AutoUpdatePhase::Checking
            | crate::update::AutoUpdatePhase::Downloading
            | crate::update::AutoUpdatePhase::Installing => format!(
                "  {}→ v{} ({}){}",
                t.warning,
                b.version,
                crate::config::tr_en("güncelleniyor…", "updating…"),
                RESET
            ),
            crate::update::AutoUpdatePhase::Ready => format!(
                "  {}→ v{} ({}){}",
                t.success,
                b.version,
                crate::config::tr_en("hazır · yeniden başlat", "ready · restart"),
                RESET
            ),
            crate::update::AutoUpdatePhase::Failed => {
                format!("  {}→ v{} (/update){}", t.error, b.version, RESET)
            }
        },
        None => String::new(),
    };
    let subtitle = format!(
        "{}Terminal-Native Autonomous Coding Agent  ·  v{}{}{}",
        t.muted,
        env!("CARGO_PKG_VERSION"),
        RESET,
        update_suffix
    );

    let center = |s: &str, w: usize| -> String {
        let vw = visible_width(s);
        let pad = w.saturating_sub(vw) / 2;
        format!("{}{}", " ".repeat(pad), s)
    };

    content.push(center(&format!("{}{}", title_colored, RESET), main_w));
    content.push(center(&subtitle, main_w));
    content.push(String::new());

    let (branch, dirty) = cached_git_info(&meta.cwd);
    let git_val = if branch.is_empty() {
        "—".to_string()
    } else if dirty > 0 {
        format!("{} (*{})", branch, dirty)
    } else {
        format!("{} (temiz)", branch)
    };

    // Two-column Bento cards when wide enough, single column when narrow.
    if main_w >= 68 {
        let card_w = ((main_w.saturating_sub(6)) / 2).clamp(28, 42);
        let total_w = card_w * 2 + 2;
        let left_pad = " ".repeat(main_w.saturating_sub(total_w) / 2);

        let left_card = render_bento_card(
            "AKTİF ORTAM",
            &[
                ("Model", meta.model_key.as_str(), t.accent),
                ("Mod", meta.access_badge.as_str(), t.success),
                ("Faz", meta.phase_badge.as_str(), t.accent_soft),
                ("Git", git_val.as_str(), t.text),
                ("Tema", t.variant.as_str(), t.warning),
            ],
            card_w,
        );
        let right_card = render_bento_card(
            "HIZLI BAŞLANGIÇ",
            &[
                ("/model", "Model ve sağlayıcı değiştir", t.accent),
                (
                    "/theme",
                    "obsidian · tokyo · catppuccin · vesper · light",
                    t.accent_soft,
                ),
                ("/name", "Ajan ismini değiştir (ör. /name Neo)", t.success),
                ("/resume", "Önceki oturuma devam et", t.text),
                ("Ctrl+B", "Sağ telemetri panelini aç/kapa", t.muted),
            ],
            card_w,
        );

        let rows_n = left_card.len().max(right_card.len());
        for i in 0..rows_n {
            let l = left_card.get(i).map(String::as_str).unwrap_or("");
            let r = right_card.get(i).map(String::as_str).unwrap_or("");
            content.push(format!("{}{}  {}", left_pad, l, r));
        }
    } else {
        let card_w = main_w.saturating_sub(4).max(24);
        let left_pad = " ".repeat(main_w.saturating_sub(card_w) / 2);
        let card = render_bento_card(
            "AKTİF ORTAM",
            &[
                ("Model", meta.model_key.as_str(), t.accent),
                ("Mod", meta.access_badge.as_str(), t.success),
                ("Git", git_val.as_str(), t.text),
                ("Tema", t.variant.as_str(), t.warning),
            ],
            card_w,
        );
        for row in card {
            content.push(format!("{}{}", left_pad, row));
        }
    }

    content.push(String::new());
    content.push(center(
        &format!(
            "{}Bir görev yazın veya {}/{} ile komut paletini açın{}",
            t.subtle, t.accent, t.subtle, RESET
        ),
        main_w,
    ));

    // Vertically center inside `body_rows`.
    let top_pad = body_rows.saturating_sub(content.len()) / 2;
    let mut out = Vec::with_capacity(body_rows);
    for _ in 0..top_pad {
        out.push(fit_width("", main_w, ""));
    }
    for row in content {
        if out.len() >= body_rows {
            break;
        }
        out.push(fit_width(&row, main_w, ""));
    }
    while out.len() < body_rows {
        out.push(fit_width("", main_w, ""));
    }
    out
}

fn render_bento_card(title: &str, rows: &[(&str, &str, &str)], width: usize) -> Vec<String> {
    let t = theme();
    let inner = width.saturating_sub(2).max(12);
    let mut out = Vec::with_capacity(rows.len() + 3);
    let hdr = format!(" {} ", title);
    let fill = inner.saturating_sub(visible_width(&hdr) + 1);
    out.push(format!(
        "{}╭─{}{}{}{}{}{}╮{}",
        t.border,
        BOLD,
        t.accent_soft,
        hdr,
        RESET,
        t.border,
        "─".repeat(fill),
        RESET
    ));
    for (k, v, col) in rows {
        let k_part = format!(" {}{:<8}{} ", t.muted, k, RESET);
        let v_avail = inner.saturating_sub(11).max(4);
        let (v_clip, v_w) = truncate_ansi_to_width(v, v_avail);
        let pad = inner.saturating_sub(10 + v_w);
        out.push(format!(
            "{}│{}{}{}{}{}{}{}│{}",
            t.border,
            RESET,
            k_part,
            col,
            v_clip,
            RESET,
            " ".repeat(pad),
            t.border,
            RESET
        ));
    }
    out.push(format!("{}╰{}╯{}", t.border, "─".repeat(inner), RESET));
    out
}

/// OMP-inspired 1-row Status Footer rendered directly beneath the bottom composer at all
/// viewport widths. Single source of truth for live telemetry: mode·phase, host, active tasks,
/// speed sparkline, context tokens/%, and key hints (never duplicated in the Top Bar or Composer).
fn build_omp_status_footer(meta: &FullScreenMeta, cols: usize, sidebar_open: bool) -> String {
    let t = theme();
    let sep = format!(" {}│{} ", t.subtle, RESET);
    let mut left_parts: Vec<String> = Vec::new();
    left_parts.push(format!(
        "{}{}{} {}·{} {}{}{}",
        t.text, meta.access_badge, RESET, t.subtle, RESET, t.accent_soft, meta.phase_badge, RESET
    ));
    if !meta.default_host.is_empty() && meta.default_host != "local" {
        left_parts.push(format!("{}@{}{}", t.accent, meta.default_host, RESET));
    }
    let tasks = crate::list_live_tasks();
    if !tasks.is_empty() {
        let done_n = tasks
            .iter()
            .filter(|x| x.status == crate::LiveTaskStatus::Done)
            .count();
        left_parts.push(format!(
            "{}▸ {}/{} görev{}",
            t.success,
            done_n,
            tasks.len(),
            RESET
        ));
    }

    let used = USED_CONTEXT_TOKENS.load(Ordering::Relaxed);
    let max = MAX_CONTEXT_TOKENS.load(Ordering::Relaxed).max(1);
    let pct = ((used as f64 / max as f64) * 100.0)
        .round()
        .clamp(0.0, 100.0) as usize;
    let pct_col = if pct >= 85 {
        t.error
    } else if pct >= 65 {
        t.warning
    } else {
        t.success
    };

    let mut right_parts: Vec<String> = Vec::new();
    if cols >= 72 {
        if let Ok(hist) = SPEED_HISTORY.lock() {
            if !hist.is_empty() {
                let speeds: Vec<f64> = hist.iter().map(|(s, _)| *s).collect();
                let last_s = speeds.last().copied().unwrap_or(0.0);
                let spark = render_sparkline(&speeds[speeds.len().saturating_sub(6)..]);
                right_parts.push(format!(
                    "{}{}{} {}{:.0} t/s{}",
                    t.accent, spark, RESET, t.muted, last_s, RESET
                ));
            }
        }
    }
    right_parts.push(format!(
        "{}{}/{}{} {}{}%{}",
        t.muted,
        format_token_short(used),
        format_token_short(max),
        RESET,
        pct_col,
        pct,
        RESET
    ));
    let sb_hint = if sidebar_open {
        "Ctrl+B ◧"
    } else {
        "Ctrl+B ▢"
    };
    if cols >= 96 {
        right_parts.push(format!(
            "{}⇧Tab mod · Ctrl+K palet · {}{}",
            t.subtle, sb_hint, RESET
        ));
    } else if cols >= 64 {
        right_parts.push(format!("{}Ctrl+K · {}{}", t.subtle, sb_hint, RESET));
    }

    let left = format!(" {}", left_parts.join(&sep));
    let right = format!("{} ", right_parts.join(&sep));
    let lw = visible_width(&left);
    let rw = visible_width(&right);
    if lw + rw + 2 <= cols {
        let gap = cols - lw - rw;
        fit_width_eol(
            &format!("{}{}{}", left, " ".repeat(gap), right),
            cols,
            t.header_bg,
        )
    } else {
        let avail = cols.saturating_sub(rw + 1);
        let (l_clip, l_w) = truncate_ansi_to_width(&left, avail);
        let gap = cols.saturating_sub(l_w + rw);
        fit_width_eol(
            &format!("{}{}{}", l_clip, " ".repeat(gap), right),
            cols,
            t.header_bg,
        )
    }
}

/// User message surface: elevated `user_bg` fill anchored by a crisp left accent rail (`┃`)
/// so sent prompts stand out immediately even on pure-black terminals.
fn render_omp_user_bubble(text: &str, width: usize) -> Vec<String> {
    let t = theme();
    let w = width.max(20);
    let inner = w.saturating_sub(6).max(12);
    let rail = format!(" {}┃{} ", t.user_bar, RESET);
    let mut out = Vec::new();
    out.push(fit_width(&rail, w, t.user_bg));
    for raw_line in text.lines() {
        for wrapped in wrap_ansi_line(raw_line, inner) {
            let line = format!("{}{}{}", rail, t.text, wrapped);
            out.push(fit_width(&line, w, t.user_bg));
        }
    }
    out.push(fit_width(&rail, w, t.user_bg));
    out
}

fn supports_kitty_inline_images() -> bool {
    if in_terminal_multiplexer() {
        return false;
    }
    let term_prog = std::env::var("TERM_PROGRAM").unwrap_or_default();
    term_prog.eq_ignore_ascii_case("ghostty")
        || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
        || std::env::var_os("KITTY_WINDOW_ID").is_some()
        || term_prog.eq_ignore_ascii_case("kitty")
}

fn supports_iterm2_inline_images() -> bool {
    if in_terminal_multiplexer() {
        return false;
    }
    let term_prog = std::env::var("TERM_PROGRAM").unwrap_or_default();
    let lc_term = std::env::var("LC_TERMINAL").unwrap_or_default();
    term_prog == "iTerm.app" || term_prog == "WezTerm" || lc_term == "iTerm2"
}

fn supports_any_inline_images() -> bool {
    supports_kitty_inline_images() || supports_iterm2_inline_images()
}

const INLINE_IMAGE_ROWS: usize = 12;

fn is_inline_image_payload(line: &str) -> bool {
    line.contains("\x1b_Ga=T,") || line.contains("\x1b]1337;File=inline=1;")
}

type InlineImageRowsCache = std::collections::HashMap<(String, usize, usize, bool), Vec<String>>;
/// OMP-style reserved-row inline image block for Ghostty/Kitty (Kitty Graphics Protocol) and
/// iTerm2/WezTerm (OSC 1337): reserves `rows - 1` blank non-plain rows and emits the image from
/// the bottom row via `DECSC (\x1b7) + CUU (\x1b[{rows-1}A) + <graphic> + DECRC (\x1b8)` so
/// row-diffing never overwrites the graphic.
static INLINE_IMAGE_ROWS_CACHE: LazyLock<Mutex<InlineImageRowsCache>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

fn build_inline_image_rows(img: &crate::router::DraggedImage, max_w: usize) -> Vec<String> {
    let img_rows: usize = INLINE_IMAGE_ROWS;
    let img_cols: usize = max_w.saturating_sub(4).clamp(24, 54);
    let is_kitty = supports_kitty_inline_images() && img.mime.eq_ignore_ascii_case("image/png");
    let cache_key = (img.path.clone(), img.size_bytes, img_cols, is_kitty);
    if let Ok(cache) = INLINE_IMAGE_ROWS_CACHE.lock() {
        if let Some(hit) = cache.get(&cache_key) {
            return hit.clone();
        }
    }
    let mut rows = Vec::with_capacity(img_rows);
    for _ in 0..(img_rows - 1) {
        rows.push("\x1b[0m".to_string());
    }
    if is_kitty {
        let b64 = img.base64.trim();
        let bytes = b64.as_bytes();
        let mut seq = format!("\x1b7\x1b[{}A  ", img_rows - 1);
        let mut offset = 0usize;
        while offset < bytes.len() {
            let end = (offset + 4096).min(bytes.len());
            let chunk = &b64[offset..end];
            let more = if end < bytes.len() { 1 } else { 0 };
            if offset == 0 {
                seq.push_str(&format!(
                    "\x1b_Ga=T,f=100,c={},r={},C=1,q=2,m={};{}\x1b\\",
                    img_cols, img_rows, more, chunk
                ));
            } else {
                seq.push_str(&format!("\x1b_Gm={};{}\x1b\\", more, chunk));
            }
            offset = end;
        }
        seq.push_str("\x1b8");
        rows.push(seq);
    } else if supports_iterm2_inline_images() {
        rows.push(format!(
            "\x1b7\x1b[{}A  \x1b]1337;File=inline=1;width={};height={};preserveAspectRatio=1:{}\x07\x1b8",
            img_rows - 1,
            img_cols,
            img_rows,
            img.base64
        ));
    } else {
        rows.clear();
    }
    if let Ok(mut cache) = INLINE_IMAGE_ROWS_CACHE.lock() {
        if cache.len() >= 16 {
            cache.clear();
        }
        cache.insert(cache_key, rows.clone());
    }
    rows
}

type LiveMdCache = Option<(u64, usize, u8, Vec<String>)>;
/// Builds the dynamically wrapped, scrollable transcript lines for the main viewport.
/// Single-slot memo for the in-flight streaming markdown so spinner ticks repaint the same
/// frame without re-rendering the whole buffer.
static LIVE_MD_CACHE: LazyLock<Mutex<LiveMdCache>> = LazyLock::new(|| Mutex::new(None));

/// Renders one markdown payload and wraps every produced line into `content_w` columns with the
/// chat `  ` gutter. This is the only place chat markdown becomes screen rows.
fn render_markdown_payload_lines(clean: &str, content_w: usize) -> Vec<String> {
    let rendered =
        MarkdownStreamRenderer::render_to_string_for_width(clean, content_w.saturating_sub(2));
    let mut built = Vec::new();
    for line in rendered.lines() {
        for w in wrap_ansi_line(line, content_w) {
            built.push(format!("  {}", w));
        }
    }
    built
}

/// Committed assistant message rows, memoized across frames by content hash.
fn render_chat_markdown_lines(clean: &str, content_w: usize) -> Vec<String> {
    let t = theme();
    let mut hasher = DefaultHasher::new();
    clean.hash(&mut hasher);
    let cache_key = (hasher.finish(), content_w, t.variant as u8);
    if let Some(hit) = MD_RENDER_CACHE
        .lock()
        .ok()
        .and_then(|c| c.get(&cache_key).cloned())
    {
        return hit;
    }
    let built = render_markdown_payload_lines(clean, content_w);
    if let Ok(mut c) = MD_RENDER_CACHE.lock() {
        if c.len() >= 512 {
            c.clear();
        }
        c.insert(cache_key, built.clone());
    }
    built
}

/// In-flight assistant markdown rows; cached by content hash in a single slot so live
/// streaming does not evict committed-message cache entries.
fn render_live_markdown_lines(md: &str, content_w: usize) -> Vec<String> {
    let t = theme();
    let clean = md.trim();
    let mut hasher = DefaultHasher::new();
    clean.hash(&mut hasher);
    let key = (hasher.finish(), content_w, t.variant as u8);
    if let Some((h, w, v, hit)) = LIVE_MD_CACHE.lock().ok().and_then(|c| c.clone()) {
        if (h, w, v) == key {
            return hit;
        }
    }
    let built = render_markdown_payload_lines(clean, content_w);
    if let Ok(mut c) = LIVE_MD_CACHE.lock() {
        *c = Some((key.0, key.1, key.2, built.clone()));
    }
    built
}

fn build_chat_lines(messages: &[ChatMessage], main_w: usize) -> Vec<String> {
    let t = theme();
    let content_w = main_w.saturating_sub(2).max(16);
    let mut raw_lines: Vec<String> = Vec::new();
    let allow_inline_imgs = supports_any_inline_images();
    // Budget cap (OMP-style): render inline graphics only for the most recent 4 user messages
    // containing images so memory & frame bytes stay bounded.
    let img_msg_cutoff = messages.len().saturating_sub(8);

    for (msg_idx, m) in messages.iter().enumerate() {
        if m.role == "system" {
            continue;
        }
        let Some(raw_content) = &m.content else {
            continue;
        };
        if m.role == "user" {
            if crate::session::is_internal_synthetic_user_message(raw_content) {
                continue;
            }
            let clean = strip_internal_tags_for_display(raw_content);
            if clean.is_empty() {
                continue;
            }
            let _ = render_user_message_block;
            raw_lines.extend(render_omp_user_bubble(&clean, main_w));
            if allow_inline_imgs && msg_idx >= img_msg_cutoff && clean.contains("🖼️") {
                for img in crate::router::extract_dragged_images_info(raw_content) {
                    raw_lines.extend(build_inline_image_rows(&img, main_w));
                }
            }
            raw_lines.push(String::new());
        } else if m.role == "assistant" {
            let clean = raw_content.trim();
            if clean.is_empty() {
                continue;
            }
            let agent_name = agent_display_name();
            let label = format!(
                "  {}✦{} {}{}{}{} ",
                t.accent, RESET, BOLD, t.text, agent_name, RESET
            );
            let rule_len = content_w.saturating_sub(visible_width(&label));
            let rule = if rule_len > 0 {
                format!("{}{}{}", t.border, "─".repeat(rule_len), RESET)
            } else {
                String::new()
            };
            raw_lines.push(format!("{}{}", label, rule));
            raw_lines.extend(render_chat_markdown_lines(clean, content_w));
            raw_lines.push(String::new());
        }
    }

    // Append active streaming/toolcard/notice lines.
    if let Ok(tr) = LIVE_TRANSCRIPT.lock() {
        for notice in &tr.notices {
            for w in wrap_ansi_line(notice, content_w) {
                raw_lines.push(format!("  {}", w));
            }
        }
        for seg in &tr.segments {
            match seg {
                LiveSegment::Ansi(lines) => {
                    for line in lines {
                        for w in wrap_ansi_line(line, content_w) {
                            raw_lines.push(w);
                        }
                    }
                }
                LiveSegment::Markdown(md) => {
                    raw_lines.extend(render_live_markdown_lines(md, content_w));
                }
            }
        }
        if !tr.partial.is_empty() {
            for w in wrap_ansi_line(&tr.partial, content_w) {
                raw_lines.push(w);
            }
        }
    }

    raw_lines
}

/// Builds the Floating Suggestion Popup (`/` or `@`) shown above the composer.
fn build_suggestion_popup(
    suggestions: &[(String, String)],
    selected: Option<usize>,
    cols: usize,
    max_rows: usize,
) -> Vec<String> {
    if suggestions.is_empty() || max_rows < 3 {
        return Vec::new();
    }
    let t = theme();
    let max_items = suggestions.len().min(5).min(max_rows - 2);
    let box_w = cols.saturating_sub(4).clamp(24, 78);
    let inner = box_w.saturating_sub(2);
    let mut out = Vec::with_capacity(max_items + 2);

    let title = " Öneriler (↑↓ seç · Tab/Enter uygula) ";
    let fill = inner.saturating_sub(visible_width(title) + 1);
    out.push(format!(
        "  {}╭─{}{}{}{}{}╮{}",
        t.border_focus,
        t.accent,
        title,
        RESET,
        t.border_focus,
        "─".repeat(fill),
        RESET
    ));

    let sel = selected.unwrap_or(0);
    let win_start = if sel >= max_items {
        sel + 1 - max_items
    } else {
        0
    };

    for (offset, (cmd, desc)) in suggestions
        .iter()
        .skip(win_start)
        .take(max_items)
        .enumerate()
    {
        let is_sel = win_start + offset == sel;
        let bg = if is_sel { t.surface_subtle } else { "" };
        let marker = if is_sel {
            format!("{}▸{}", t.accent, RESET)
        } else {
            " ".to_string()
        };
        let cmd_style = if is_sel {
            format!("{}{}", BOLD, t.accent)
        } else {
            t.text.to_string()
        };
        let row_body = format!(
            " {} {}{:<18}{} {}{}{}",
            marker, cmd_style, cmd, RESET, t.muted, desc, RESET
        );
        let fitted = fit_width(&row_body, inner, bg);
        out.push(format!(
            "  {}│{}{}{}│{}",
            t.border_focus, RESET, fitted, t.border_focus, RESET
        ));
    }

    out.push(format!(
        "  {}╰{}╯{}",
        t.border_focus,
        "─".repeat(inner),
        RESET
    ));
    out
}

/// Parameters for rendering the bottom Floating Composer.
pub struct ComposerView<'a> {
    pub chars: &'a [char],
    pub cursor_pos: usize,
    pub selection: Option<(usize, usize)>,
    pub suggestions: &'a [(String, String)],
    pub suggestion_idx: Option<usize>,
    pub busy_label: Option<&'a str>,
    pub busy_elapsed_secs: Option<f64>,
    pub queued_count: usize,
    /// When busy and the user is typing: `Some(true)` = STEER, `Some(false)` = QUEUE.
    pub steer_mode: Option<bool>,
}

/// Renders the entire Full-Screen App frame (Top Bar + Body/Sidebar + Floating Composer)
/// using row-level differential updates inside a single DEC synchronized block.
pub fn render_fullscreen_frame(meta: &FullScreenMeta, composer: &ComposerView<'_>) {
    if !is_fullscreen_active() {
        return;
    }
    let (rows, cols) = term_size();
    let rows = rows.max(12);
    let cols = cols.max(30);
    let t = theme();

    let sidebar_open = is_sidebar_enabled() && cols >= SIDEBAR_MIN_COLS;
    let sidebar_w = if sidebar_open {
        if cols >= 108 {
            SIDEBAR_WIDTH
        } else {
            26
        }
    } else {
        0
    };
    let main_w = if sidebar_open {
        cols.saturating_sub(sidebar_w + 1).max(24)
    } else {
        cols
    };

    // Build composer + OMP 1-row status footer first so we know exact height reserved at bottom.
    let (composer_lines, cursor_rel_row, cursor_col) = build_composer(meta, composer, cols);
    // The popup yields first on short terminals: 2 top rows, 3 body rows and the footer stay.
    let popup_rows = rows.saturating_sub(composer_lines.len() + 6);
    let popup_lines = build_suggestion_popup(
        composer.suggestions,
        composer.suggestion_idx,
        cols,
        popup_rows,
    );
    let footer_line = build_omp_status_footer(meta, cols, sidebar_open);
    let bottom_h = popup_lines.len() + composer_lines.len() + 1;
    let top_h = 2usize;
    let body_rows = rows.saturating_sub(top_h + bottom_h).max(3);
    LAST_BODY_HEIGHT.store(body_rows, Ordering::Relaxed);

    // Build main viewport content (either Bento Welcome or scrollable responsive transcript).
    let has_chat = meta
        .last_messages
        .iter()
        .any(|m| m.role == "user" || m.role == "assistant")
        || LIVE_TRANSCRIPT
            .lock()
            .map(|tr| !tr.segments.is_empty() || !tr.partial.is_empty() || !tr.notices.is_empty())
            .unwrap_or(false);

    let main_lines: Vec<String> = if !has_chat {
        MAX_SCROLL_OFFSET.store(0, Ordering::Relaxed);
        SCROLL_OFFSET.store(0, Ordering::Relaxed);
        SCROLLBAR_COL.store(0, Ordering::Relaxed);
        build_welcome_canvas(meta, main_w, body_rows)
    } else {
        let all_lines = std::sync::Arc::new(build_chat_lines(
            &meta.last_messages,
            main_w.saturating_sub(1),
        ));
        if let Ok(mut slot) = LAST_ALL_LINES.lock() {
            *slot = std::sync::Arc::clone(&all_lines);
        }
        let total = all_lines.len();
        let prev_total = LAST_TOTAL_LINES.swap(total, Ordering::Relaxed);
        let max_off = total.saturating_sub(body_rows);
        MAX_SCROLL_OFFSET.store(max_off, Ordering::Relaxed);
        let mut off = SCROLL_OFFSET.load(Ordering::Relaxed);
        if off > 0 && prev_total > 0 && total > prev_total {
            // Keep the viewport anchored to the lines the user scrolled up to read
            // while new streaming output appends at the bottom.
            off = off.saturating_add(total - prev_total);
            SCROLL_OFFSET.store(off, Ordering::Relaxed);
        }
        if off > max_off {
            off = max_off;
            SCROLL_OFFSET.store(off, Ordering::Relaxed);
        }
        let end = total.saturating_sub(off);
        let start = end.saturating_sub(body_rows);
        VIEWPORT_START.store(start, Ordering::Relaxed);
        let slice = &all_lines[start..end];

        // Optional 1-column scrollbar on the right edge of the main pane when scrollable.
        let show_bar = total > body_rows;
        SCROLLBAR_COL.store(if show_bar { main_w } else { 0 }, Ordering::Relaxed);
        let thumb_h = if show_bar {
            ((body_rows * body_rows) / total.max(1)).clamp(1, body_rows)
        } else {
            0
        };
        let thumb_top = if show_bar && max_off > 0 {
            let frac = (max_off - off) as f64 / max_off as f64;
            (frac * (body_rows.saturating_sub(thumb_h)) as f64).round() as usize
        } else {
            0
        };

        let text_w = if show_bar {
            main_w.saturating_sub(1)
        } else {
            main_w
        };
        LAST_MAIN_TEXT_WIDTH.store(text_w, Ordering::Relaxed);
        let active_sel = VIEWPORT_SELECTION
            .lock()
            .ok()
            .and_then(|s| *s)
            .filter(|s| s.anchor != s.focus && s.width == text_w);
        let mut raw_viewport_rows = Vec::with_capacity(body_rows);
        let mut out = Vec::with_capacity(body_rows);
        // Align short chats to the top for natural reading flow.
        for r in 0..body_rows {
            let line = slice.get(r).map(String::as_str).unwrap_or("");
            // Avoid emitting `CUU (\x1b[11A)` when the top of an inline image has scrolled
            // above the viewport — otherwise the graphic paints over the top header bar.
            let safe_line = if r < INLINE_IMAGE_ROWS - 1 && is_inline_image_payload(line) {
                ""
            } else {
                line
            };
            let fitted = fit_width(safe_line, text_w, "");
            raw_viewport_rows.push(fitted.clone());
            let painted = if let Some(sel) = active_sel {
                let ((sc, sr), (ec, er)) = normalize_selection(sel.anchor, sel.focus);
                // Selection rows name transcript lines: this one is `start + r` rows into it.
                let term_row = 3 + start + r;
                if term_row >= sr && term_row <= er {
                    let col_lo = if term_row == sr { sc } else { 1 };
                    let col_hi = if term_row == er { ec } else { text_w };
                    highlight_row_selection(&fitted, col_lo, col_hi)
                } else {
                    fitted
                }
            } else {
                fitted
            };
            if show_bar {
                let dragging = SCROLLBAR_DRAGGING.load(Ordering::Relaxed);
                let bar_ch = if r >= thumb_top && r < thumb_top + thumb_h {
                    if dragging {
                        format!("{}█{}", t.accent, RESET)
                    } else {
                        format!("{}█{}", t.accent_soft, RESET)
                    }
                } else {
                    format!("{}│{}", t.subtle, RESET)
                };
                out.push(format!("{}\x1b[{}G{}", painted, main_w, bar_ch));
            } else {
                out.push(painted);
            }
        }
        if let Ok(mut store) = LAST_VIEWPORT_ANSI_ROWS.lock() {
            *store = raw_viewport_rows;
        }
        out
    };

    let overlay_open = !sidebar_open && SIDEBAR_OVERLAY.load(Ordering::Relaxed) && cols >= 36;
    if !overlay_open {
        SIDEBAR_OVERLAY_START_COL.store(0, Ordering::Relaxed);
    }

    let scroll_off = SCROLL_OFFSET.load(Ordering::Relaxed);
    let top_lines = build_top_bar(meta, cols, scroll_off, sidebar_open || overlay_open);

    // Composite final `rows` lines.
    let mut frame: Vec<String> = Vec::with_capacity(rows);
    for l in top_lines {
        frame.push(l);
    }

    if sidebar_open {
        let sb_lines = build_sidebar(meta, body_rows, sidebar_w);
        let div_col = main_w + 1;
        for r in 0..body_rows {
            let l = main_lines.get(r).map(String::as_str).unwrap_or("");
            let s = sb_lines.get(r).map(String::as_str).unwrap_or("");
            frame.push(format!("{}\x1b[{}G{}│{}{}", l, div_col, t.border, RESET, s));
        }
    } else if overlay_open {
        let ov_w = cols.saturating_sub(6).clamp(24, 34);
        let div_col = cols.saturating_sub(ov_w);
        SIDEBAR_OVERLAY_START_COL.store(div_col, Ordering::Relaxed);
        let sb_lines = build_sidebar(meta, body_rows, ov_w);
        for r in 0..body_rows {
            let l = main_lines.get(r).map(String::as_str).unwrap_or("");
            let (left_clip, _) = truncate_ansi_to_width(l, div_col.saturating_sub(1));
            let s = sb_lines.get(r).map(String::as_str).unwrap_or("");
            frame.push(format!(
                "{}{}\x1b[{}G{}┃{}{}",
                t.muted, left_clip, div_col, t.accent, RESET, s
            ));
        }
    } else {
        for l in main_lines {
            frame.push(l);
        }
    }

    for l in popup_lines {
        frame.push(fit_width(&l, cols, ""));
    }
    let composer_start_row = frame.len();
    for l in composer_lines {
        frame.push(l);
    }
    frame.push(footer_line);

    // Clamp or pad to exact `rows`.
    frame.truncate(rows);
    while frame.len() < rows {
        frame.push(fit_width("", cols, ""));
    }

    // Overlay any active floating toast notification in the top-right corner below Top Bar.
    overlay_toast_on_frame(&mut frame, cols, top_h);

    // Emit row-level differential frame inside DEC synchronized output.
    let cursor_abs_row = (composer_start_row + cursor_rel_row + 1).min(rows);
    let cursor_abs_col = cursor_col.clamp(1, cols);
    let show_cursor = !SCROLLBAR_DRAGGING.load(Ordering::Relaxed);
    emit_diff_frame(
        &frame,
        rows,
        cols,
        cursor_abs_row,
        cursor_abs_col,
        show_cursor,
    );
}

fn overlay_toast_on_frame(frame: &mut [String], cols: usize, top_h: usize) {
    let active_msg = if let Ok(mut q) = TOAST_QUEUE.lock() {
        q.retain(|(_, ts)| ts.elapsed() < Duration::from_millis(4500));
        q.last().map(|(m, _)| m.clone())
    } else {
        None
    };
    let Some(msg) = active_msg else {
        return;
    };
    if frame.len() <= top_h + 2 || cols < 36 {
        return;
    }
    let t = theme();
    let max_toast_w = (cols / 2).clamp(24, 52);
    let inner = max_toast_w.saturating_sub(4);
    let (clipped, vw) = truncate_ansi_to_width(&msg, inner);
    let box_w = vw + 4;
    let toast_row = format!(
        "{}╭{}╮{}",
        t.accent,
        "─".repeat(box_w.saturating_sub(2)),
        RESET
    );
    let toast_body = format!(
        "{}│{} {}{}{} {}│{}",
        t.accent, RESET, t.text, clipped, RESET, t.accent, RESET
    );
    let toast_bot = format!(
        "{}╰{}╯{}",
        t.accent,
        "─".repeat(box_w.saturating_sub(2)),
        RESET
    );
    let left_keep = cols.saturating_sub(box_w + 1);
    for (offset, piece) in [toast_row, toast_body, toast_bot].into_iter().enumerate() {
        let row_idx = top_h + offset;
        if row_idx < frame.len() {
            let (l_clip, l_w) = truncate_ansi_to_width(&frame[row_idx], left_keep);
            let pad = left_keep.saturating_sub(l_w);
            frame[row_idx] = format!("{}{}{}{} ", l_clip, RESET, " ".repeat(pad), piece);
        }
    }
}

fn build_composer(
    meta: &FullScreenMeta,
    c: &ComposerView<'_>,
    cols: usize,
) -> (Vec<String>, usize, usize) {
    let t = theme();
    let box_w = cols.saturating_sub(2).max(20);
    let inner = box_w.saturating_sub(2);
    let border_col = if c.busy_label.is_some() && !c.chars.is_empty() {
        match c.steer_mode {
            Some(true) => t.warning,
            Some(false) => t.accent,
            None => t.accent_soft,
        }
    } else if c.busy_label.is_some() {
        t.accent_soft
    } else {
        t.border_focus
    };

    let queued_total = c.queued_count;
    let queued_items = if queued_total > 0 {
        crate::list_queued_messages()
    } else {
        Vec::new()
    };
    let steer_total = crate::steer_message_count();
    let queue_pill = match (steer_total > 0, queued_total > 0) {
        (true, true) => format!(
            " · {}⚡ Steer {}{} · {}📥 {} {}{}",
            t.warning,
            steer_total,
            RESET,
            t.success,
            crate::config::tr_en("Sırada", "Queued"),
            queued_total,
            RESET
        ),
        (true, false) => format!(" · {}⚡ Steer {}{}", t.warning, steer_total, RESET),
        (false, true) => format!(
            " · {}📥 {} {}{}",
            t.warning,
            crate::config::tr_en("Sırada", "Queued"),
            queued_total,
            RESET
        ),
        (false, false) => String::new(),
    };

    // Top border with live status, Steer/Queue intervention pill, or prompt label.
    let top_title = if let Some(lbl) = c.busy_label {
        const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let idx = ((c.busy_elapsed_secs.unwrap_or(0.0) * 10.0) as usize) % FRAMES.len();
        let secs = c.busy_elapsed_secs.unwrap_or(0.0);
        if !c.chars.is_empty() {
            match c.steer_mode {
                Some(true) => format!(
                    " {}⚡ STEER{} {}· Anında araya gir (Enter: gönder · Tab: QUEUE){}{} ",
                    t.warning, RESET, t.muted, RESET, queue_pill
                ),
                Some(false) => format!(
                    " {}📥 QUEUE{} {}· Sıraya al (Enter: ekle · Tab: STEER){}{} ",
                    t.accent, RESET, t.muted, RESET, queue_pill
                ),
                None => format!(
                    " {}{} {}{} {}({:.1}s · Esc: durdur){}{} ",
                    t.accent, FRAMES[idx], lbl, RESET, t.muted, secs, RESET, queue_pill
                ),
            }
        } else {
            format!(
                " {}{} {}{} {}({:.1}s · Esc: durdur){}{} ",
                t.accent, FRAMES[idx], lbl, RESET, t.muted, secs, RESET, queue_pill
            )
        }
    } else if queued_total > 0 {
        format!(
            " {}❯{} {}📥 Sırada {} mesaj{} ",
            t.accent, RESET, t.warning, queued_total, RESET
        )
    } else {
        format!(" {}❯{} {}Mesaj yazın{} ", t.accent, RESET, t.muted, RESET)
    };
    let max_title_w = inner.saturating_sub(2).max(6);
    let (top_title_fit, top_title_w) = truncate_ansi_to_width(&top_title, max_title_w);
    let top_fill = inner.saturating_sub(top_title_w + 1);
    let top_border = format!(
        " {}╭─{}{}{}{}{}╮{}",
        border_col,
        top_title_fit,
        RESET,
        border_col,
        "─".repeat(top_fill),
        "",
        RESET
    );

    // Input content line(s) — up to 3 visible wrapped lines.
    let prompt_pfx = format!(" {}❯{} ", t.accent, RESET);
    let pfx_w = 3usize;
    let text_avail = inner.saturating_sub(pfx_w + 1).max(8);

    let (input_rows, cur_row, cur_col_in_text) = if c.chars.is_empty() {
        let placeholder = if c.busy_label.is_some() {
            format!("{}Yazarak yönlendirebilirsiniz...{}", t.subtle, RESET)
        } else {
            format!("{}Görev, /komut veya @dosya...{}", t.subtle, RESET)
        };
        (
            vec![format!("{}{}", prompt_pfx, placeholder)],
            0usize,
            0usize,
        )
    } else {
        let mut lines_out: Vec<String> = Vec::new();
        let mut cur_line = String::new();
        let mut cur_w = 0usize;
        let mut cursor_r = 0usize;
        let mut cursor_x = 0usize;
        for (i, &ch) in c.chars.iter().enumerate() {
            if ch == '\n' {
                if i == c.cursor_pos {
                    cursor_r = lines_out.len();
                    cursor_x = cur_w;
                }
                lines_out.push(std::mem::take(&mut cur_line));
                cur_w = 0;
                continue;
            }
            let cw = crate::ansi::char_display_width(ch);
            if cur_w + cw > text_avail && cur_w > 0 {
                lines_out.push(std::mem::take(&mut cur_line));
                cur_w = 0;
            }
            if i == c.cursor_pos {
                cursor_r = lines_out.len();
                cursor_x = cur_w;
            }
            let in_sel = c.selection.is_some_and(|(s, e)| i >= s && i < e);
            if in_sel {
                cur_line.push_str(t.surface_subtle);
                cur_line.push(ch);
                cur_line.push_str(RESET);
                cur_line.push_str(t.composer_bg);
                cur_line.push_str(t.text);
            } else {
                cur_line.push(ch);
            }
            cur_w += cw;
        }
        if c.cursor_pos >= c.chars.len() {
            cursor_r = lines_out.len();
            cursor_x = cur_w;
        }
        lines_out.push(cur_line);

        // Keep at most 3 rows around the cursor so the composer stays compact.
        let total = lines_out.len();
        let start = if total <= 3 {
            0
        } else if cursor_r + 1 >= total {
            total - 3
        } else {
            cursor_r.saturating_sub(1).min(total - 3)
        };
        let mut rendered = Vec::new();
        for (idx, l) in lines_out.iter().enumerate().skip(start).take(3) {
            let pfx = if idx == 0 { prompt_pfx.as_str() } else { "   " };
            rendered.push(format!("{}{}{}{}", pfx, t.text, l, RESET));
        }
        (rendered, cursor_r.saturating_sub(start), cursor_x)
    };

    let mut out = Vec::with_capacity(input_rows.len() + 4);
    let mut header_rows = 1usize; // top_border
    if queued_total > 0 || steer_total > 0 {
        let preview_raw = queued_items
            .first()
            .map(|s| s.replace(['\n', '\r'], " "))
            .unwrap_or_default();
        let hint = if queued_total > 1 {
            crate::config::tr_en(
                "↑ düzenle · /queue seç · Ctrl+X iptal",
                "↑ edit · /queue pick · Ctrl+X cancel",
            )
        } else {
            crate::config::tr_en("↑ düzenle · Ctrl+X iptal", "↑ edit · Ctrl+X cancel")
        };
        let prefix = if steer_total > 0 && queued_total == 0 {
            format!(
                "  {}⚡ {} ({}){}  {}· {}{}",
                t.warning,
                crate::config::tr_en("Steer beklemede", "Steer pending"),
                steer_total,
                RESET,
                t.muted,
                hint,
                RESET
            )
        } else {
            let label = format!(
                "  {}📥 {} ({}):{} ",
                t.warning,
                crate::config::tr_en("Sırada", "Queued"),
                queued_total,
                RESET
            );
            let suffix = format!("  {}· {}{}", t.muted, hint, RESET);
            let budget = cols
                .saturating_sub(visible_width(&label) + visible_width(&suffix) + 2)
                .max(8);
            let (clipped, _) = crate::ansi::truncate_ansi_to_width_ellipsis(&preview_raw, budget);
            format!("{}{}{}{}{}", label, t.text, clipped, RESET, suffix)
        };
        out.push(fit_width(&prefix, cols, ""));
        header_rows += 1;
    }
    out.push(fit_width(&top_border, cols, ""));
    for r in &input_rows {
        let inner_fit = fit_width(r, inner, t.composer_bg);
        out.push(fit_width(
            &format!(
                " {}│{}{}{}│{}",
                border_col, RESET, inner_fit, border_col, RESET
            ),
            cols,
            "",
        ));
    }

    // Clean, minimal bottom border — all telemetry and key hints live exclusively in the
    // 1-row OMP status footer directly below so nothing is ever duplicated.
    let _ = meta;
    let bot_border = format!(" {}╰{}╯{}", border_col, "─".repeat(inner), RESET);
    out.push(fit_width(&bot_border, cols, ""));

    // Cursor sits inside `input_rows` (offset +header_rows), column = 1(" ") + 1("│") + pfx_w + cur_col_in_text + 1 (1-based)
    let cursor_rel_row = header_rows + cur_row;
    let cursor_col = 2 + pfx_w + cur_col_in_text + 1;
    (out, cursor_rel_row, cursor_col)
}

fn emit_diff_frame(
    frame: &[String],
    rows: usize,
    cols: usize,
    cursor_row: usize,
    cursor_col: usize,
    show_cursor: bool,
) {
    let mut out = String::with_capacity(rows * 64);
    out.push_str(SYNC_START);
    out.push_str("\x1b[?25l\x1b[?7l");

    let full_repaint = if let Ok(mut diff) = SCREEN_DIFF.lock() {
        let resized =
            diff.rows != rows || diff.cols != cols || diff.prev_lines.len() != frame.len();
        let prev_kitty_rows: Vec<usize> = diff
            .prev_lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| l.contains("\x1b_Ga=T,").then_some(i))
            .collect();
        let cur_kitty_rows: Vec<usize> = frame
            .iter()
            .enumerate()
            .filter_map(|(i, l)| l.contains("\x1b_Ga=T,").then_some(i))
            .collect();
        // Clear stale Kitty Graphics placements only when an image row moved, appeared, left
        // the viewport, or a resize cleared the screen so screenshots never linger as ghosts.
        let kitty_layout_changed =
            prev_kitty_rows != cur_kitty_rows || (resized && !prev_kitty_rows.is_empty());
        if kitty_layout_changed && supports_kitty_inline_images() {
            out.push_str("\x1b_Ga=d,d=a,q=2\x1b\\");
        }
        if resized {
            out.push_str("\x1b[r\x1b[2J\x1b[3J\x1b[H");
            for (r, line) in frame.iter().enumerate() {
                // Clear the row BEFORE painting so `?7l` (no auto-wrap) leaving the cursor
                // on column `cols` never lets trailing `\x1b[K` wipe out the rightmost scrollbar cell.
                out.push_str(&format!("\x1b[{};1H\x1b[0m\x1b[2K{}\x1b[0m", r + 1, line));
            }
            diff.rows = rows;
            diff.cols = cols;
            diff.prev_lines = frame.to_vec();
            true
        } else {
            for (r, line) in frame.iter().enumerate() {
                let force_kitty = kitty_layout_changed && line.contains("\x1b_Ga=T,");
                if diff.prev_lines[r] != *line || force_kitty {
                    out.push_str(&format!("\x1b[{};1H\x1b[0m\x1b[2K{}\x1b[0m", r + 1, line));
                    diff.prev_lines[r] = line.clone();
                }
            }
            false
        }
    } else {
        for (r, line) in frame.iter().enumerate() {
            out.push_str(&format!("\x1b[{};1H\x1b[0m\x1b[2K{}\x1b[0m", r + 1, line));
        }
        true
    };
    let _ = full_repaint;

    out.push_str("\x1b[?7h");
    if show_cursor {
        out.push_str(&format!("\x1b[{};{}H\x1b[?25h", cursor_row, cursor_col));
    }
    out.push_str(SYNC_END);
    print!("{}", out);
    let _ = io::stdout().flush();
}

/// Renders a live streaming frame from `LiveSpinner` using the cached `FullScreenMeta`.
pub fn render_live_spinner_fullscreen(
    label: &str,
    elapsed_secs: f64,
    draft_chars: &[char],
    draft_cursor: usize,
    queued_count: usize,
    steer_mode: Option<bool>,
) {
    if !is_fullscreen_active() {
        return;
    }
    let meta = META_STORE.lock().map(|g| g.clone()).unwrap_or_default();
    let composer = ComposerView {
        chars: draft_chars,
        cursor_pos: draft_cursor,
        selection: None,
        suggestions: &[],
        suggestion_idx: None,
        busy_label: Some(label),
        busy_elapsed_secs: Some(elapsed_secs),
        queued_count,
        steer_mode,
    };
    render_fullscreen_frame(&meta, &composer);
}

/// Immediately repaints the full-screen viewport after non-spinner live output (e.g. tool cards
/// emitted between spinner phases) so the bottom composer never disappears or gets overwritten.
pub fn repaint_live_stream() {
    if !is_fullscreen_active() {
        return;
    }
    let (label, elapsed, draft_chars, draft_cursor, steer_mode) =
        if let Ok(state) = crate::hud::SPINNER_SCREEN.lock() {
            let lbl = if state.label.is_empty() {
                "Çalışıyor".to_string()
            } else {
                state.label.clone()
            };
            let el = state
                .started_at
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            (
                lbl,
                el,
                state.typing_buf.clone(),
                state.typing_cursor,
                state.steer_mode,
            )
        } else {
            ("Çalışıyor".to_string(), 0.0, Vec::new(), 0, None)
        };
    render_live_spinner_fullscreen(
        &label,
        elapsed,
        &draft_chars,
        draft_cursor,
        crate::queued_message_count(),
        steer_mode,
    );
}

/// Renders a centered floating Approval Gate modal in Full-Screen mode and reads a single
/// keypress (`e`/`y` = approve, `s` = sovereign, `h`/`n`/Esc/Enter/Ctrl+C = deny) without
/// scrolling or corrupting the alternate screen buffer.
pub fn ask_approval_modal(
    action_title: &str,
    detail: &str,
    access_short_badge: &str,
) -> Option<char> {
    if !is_fullscreen_active() {
        return None;
    }
    let t = theme();
    let (rows, cols) = term_size();
    let modal_w = cols.saturating_sub(6).clamp(38, 76);
    let inner = modal_w.saturating_sub(2);

    let mut body: Vec<String> = Vec::new();
    let (title_clip, _) = truncate_ansi_to_width(action_title, inner.saturating_sub(2));
    body.push(format!(" {}{}{}{}", BOLD, t.text, title_clip, RESET));
    body.push(String::new());
    for line in detail.lines().take(6) {
        let (l_clip, _) = truncate_ansi_to_width(line, inner.saturating_sub(2));
        body.push(format!(" {}{}{}", t.muted, l_clip, RESET));
    }
    body.push(String::new());
    let hint = crate::config::tr_en(
        "[E] Evet  ·  [H] Hayır (Esc/Enter)  ·  [S] Sovereign",
        "[Y] Yes  ·  [N] No (Esc/Enter)  ·  [S] Sovereign",
    );
    let (hint_clip, _) = truncate_ansi_to_width(hint, inner.saturating_sub(2));
    body.push(format!(" {}{}{}{}", BOLD, t.warning, hint_clip, RESET));

    let modal_h = body.len() + 2;
    let top_row = rows.saturating_sub(modal_h) / 2 + 1;
    let left_col = cols.saturating_sub(modal_w) / 2 + 1;

    let clean_access = clean_badge_label(access_short_badge);
    let hdr_txt = format!(
        " ◆ {} ({}) ",
        crate::config::tr_en("SPAVN ERİŞİM KAPISI", "SPAVN ACCESS GATE"),
        clean_access
    );
    let (hdr_clip, hdr_w) = truncate_ansi_to_width(&hdr_txt, inner.saturating_sub(2));
    let hdr_fill = inner.saturating_sub(hdr_w + 1);
    suspend_mouse_tracking();
    let mut out = String::from(SYNC_START);
    out.push_str("\x1b[?25l\x1b[?7l");
    out.push_str(&format!(
        "\x1b[{};{}H{}╭─{}{}{}{}{}╮{}",
        top_row,
        left_col,
        t.warning,
        BOLD,
        hdr_clip,
        RESET,
        t.warning,
        "─".repeat(hdr_fill),
        RESET
    ));
    for (idx, line) in body.iter().enumerate() {
        let fitted = fit_width(line, inner, t.composer_bg);
        out.push_str(&format!(
            "\x1b[{};{}H{}│{}{}{}│{}",
            top_row + 1 + idx,
            left_col,
            t.warning,
            RESET,
            fitted,
            t.warning,
            RESET
        ));
    }
    out.push_str(&format!(
        "\x1b[{};{}H{}╰{}╯{}\x1b[?7h{}",
        top_row + 1 + body.len(),
        left_col,
        t.warning,
        "─".repeat(inner),
        RESET,
        SYNC_END
    ));
    print!("{}", out);
    let _ = io::stdout().flush();

    let mut orig = crate::hud::dock::empty_termios();
    let has_tty = unsafe { crate::hud::dock::tcgetattr(0, &mut orig) == 0 };
    let _guard = has_tty.then(|| crate::hud::dock::TermiosGuard(orig));
    suspend_mouse_tracking();
    if has_tty {
        crate::hud::dock::enter_raw_mode(&orig, 1);
    }
    let mut buf = [0u8; 4096];
    let choice = loop {
        match crate::hud::keys::read_picker_events(&mut buf, 30) {
            crate::hud::keys::PickerRead::Retry | crate::hud::keys::PickerRead::Interrupted => {
                continue;
            }
            crate::hud::keys::PickerRead::Eof => break 'h',
            crate::hud::keys::PickerRead::Events(events) => {
                let mut picked = None;
                for ev in events {
                    match ev {
                        crate::hud::keys::PickerEvent::Text(s) => {
                            for ch in s.chars() {
                                match ch {
                                    'e' | 'E' | 'y' | 'Y' => {
                                        picked = Some('e');
                                        break;
                                    }
                                    's' | 'S' => {
                                        picked = Some('s');
                                        break;
                                    }
                                    'h' | 'H' | 'n' | 'N' => {
                                        picked = Some('h');
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        crate::hud::keys::PickerEvent::Enter
                        | crate::hud::keys::PickerEvent::Esc
                        | crate::hud::keys::PickerEvent::CtrlC => {
                            picked = Some('h');
                        }
                        // Ignore stray scroll/arrow/mouse events so they never silently deny.
                        _ => {}
                    }
                    if picked.is_some() {
                        break;
                    }
                }
                if let Some(c) = picked {
                    break c;
                }
            }
        }
    };
    drop(_guard);
    resume_mouse_tracking();
    invalidate_screen_diff();
    repaint_live_stream();
    Some(choice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sgr_mouse_wheel_up_and_down() {
        assert_eq!(parse_sgr_mouse_wheel(b"\x1b[<64;42;12M"), Some((12, -3)));
        assert_eq!(parse_sgr_mouse_wheel(b"\x1b[<65;10;5M"), Some((11, 3)));
        assert_eq!(parse_sgr_mouse_wheel(b"\x1b[<0;10;5M"), Some((10, 0)));
        assert_eq!(parse_sgr_mouse_wheel(b"\x1b[A"), None);
    }

    #[test]
    fn wrap_ansi_line_preserves_color_and_bounds_width() {
        let styled = "\x1b[38;2;110;212;255mhello world from spavn fullscreen tui\x1b[0m";
        let wrapped = wrap_ansi_line(styled, 16);
        assert!(wrapped.len() >= 3);
        for line in &wrapped {
            assert!(
                visible_width(line) <= 16,
                "wrapped line exceeded width: {:?}",
                line
            );
        }
        assert!(wrapped[1].contains("\x1b[38;2;110;212;255m"));
    }

    #[test]
    fn welcome_canvas_fits_exact_viewport_dimensions() {
        let meta = FullScreenMeta {
            model_key: "gemini-4-neon-medium".into(),
            access_badge: "AUTO".into(),
            phase_badge: "CODE".into(),
            default_host: "local".into(),
            cwd: "/tmp/demo".into(),
            ..Default::default()
        };
        let wide = build_welcome_canvas(&meta, 100, 24);
        assert_eq!(wide.len(), 24);
        let narrow = build_welcome_canvas(&meta, 50, 18);
        assert_eq!(narrow.len(), 18);
    }

    #[test]
    fn sidebar_fits_exact_body_rows_and_width() {
        let meta = FullScreenMeta {
            model_key: "test-model".into(),
            access_badge: "AUTO".into(),
            phase_badge: "CODE".into(),
            default_host: "local".into(),
            ..Default::default()
        };
        let sb = build_sidebar(&meta, 20, SIDEBAR_WIDTH);
        assert_eq!(sb.len(), 20);
        for row in &sb {
            assert_eq!(visible_width(row), SIDEBAR_WIDTH);
        }
    }

    #[test]
    fn top_bar_fits_exact_columns() {
        let meta = FullScreenMeta {
            model_key: "gemini-4-neon-medium".into(),
            access_badge: "AUTO".into(),
            phase_badge: "CODE".into(),
            cwd: "/tmp/spavn-cli".into(),
            ..Default::default()
        };
        let top = build_top_bar(&meta, 110, 0, true);
        assert_eq!(top.len(), 2);
        assert_eq!(visible_width(&top[0]), 110);
        assert_eq!(visible_width(&top[1]), 110);
    }

    #[test]
    fn parse_sgr_mouse_event_detects_left_click_and_wheel() {
        assert_eq!(
            parse_sgr_mouse_event(b"\x1b[<0;108;1M"),
            Some((
                11,
                SgrMouseEvent::LeftClick {
                    col: 108,
                    row: 1,
                    plain: true
                }
            ))
        );
        assert_eq!(
            parse_sgr_mouse_event(b"\x1b[<0;108;1m"),
            Some((
                11,
                SgrMouseEvent::LeftRelease {
                    col: 108,
                    row: 1,
                    plain: true
                }
            ))
        );
        assert_eq!(
            parse_sgr_mouse_event(b"\x1b[<64;10;5M"),
            Some((11, SgrMouseEvent::Wheel(-3)))
        );
    }

    #[test]
    fn mouse_on_seq_never_enables_any_motion_and_respects_toggle() {
        set_fullscreen_mouse(true);
        let seq = mouse_on_seq();
        assert!(seq.contains("\x1b[?1006h"));
        assert!(!seq.contains("1003h"));

        set_fullscreen_mouse(false);
        assert_eq!(mouse_on_seq(), "");

        // Motion packets (code 35) are still consumed silently so they never leak to input.
        assert_eq!(
            parse_sgr_mouse_event(b"\x1b[<35;40;7M"),
            Some((11, SgrMouseEvent::Other))
        );
        FULLSCREEN_MOUSE_OVERRIDE.store(-1, Ordering::SeqCst);
    }

    #[test]
    fn sparkline_renders_bounded_unicode_bars() {
        let s = render_sparkline(&[10.0, 25.0, 50.0, 40.0, 80.0]);
        assert_eq!(s.chars().count(), 5);
        assert_eq!(s.chars().next(), Some('▁'));
        assert_eq!(s.chars().last(), Some('█'));
        assert!(render_sparkline(&[]).is_empty());
    }

    #[test]
    fn compact_telemetry_bar_fits_narrow_widths() {
        let meta = FullScreenMeta {
            model_key: "gemini-4-neon-medium".into(),
            access_badge: "AUTO".into(),
            phase_badge: "CODE".into(),
            default_host: "local".into(),
            quota_badge: "quota 82%".into(),
            ..Default::default()
        };
        for w in [50usize, 72, 92] {
            let line = build_compact_telemetry_bar(&meta, w);
            assert_eq!(visible_width(&line), w);
        }
    }

    #[test]
    fn composer_truncates_overlong_busy_label_and_shows_steer_pill() {
        let meta = FullScreenMeta {
            access_badge: "AUTO".into(),
            phase_badge: "CODE".into(),
            ..Default::default()
        };
        let draft: Vec<char> = "durdur şunu".chars().collect();
        let view = ComposerView {
            chars: &draft,
            cursor_pos: draft.len(),
            selection: None,
            suggestions: &[],
            suggestion_idx: None,
            busy_label: Some(
                "⚡ read /very/long/path/to/some/deeply/nested/file.rs · hazırlanıyor (999 B)",
            ),
            busy_elapsed_secs: Some(3.2),
            queued_count: 0,
            steer_mode: Some(true),
        };
        let (lines, _, _) = build_composer(&meta, &view, 70);
        for l in &lines {
            assert_eq!(visible_width(l), 70);
        }
        assert!(lines[0].contains("STEER"));
    }

    #[test]
    fn suggestion_popup_shrinks_on_short_terminals() {
        let items: Vec<(String, String)> = (0..8)
            .map(|i| (format!("/cmd{i}"), "desc".to_string()))
            .collect();
        assert_eq!(build_suggestion_popup(&items, Some(0), 80, 20).len(), 7);
        assert_eq!(build_suggestion_popup(&items, Some(6), 80, 4).len(), 4);
        assert!(build_suggestion_popup(&items, None, 80, 2).is_empty());
    }

    #[test]
    fn fit_width_never_emits_cursor_moving_controls() {
        let row = fit_width("a\tb\x08\x0b\x0cc", 10, "");
        assert!(!row.contains(['\t', '\x08', '\x0b', '\x0c']), "{row:?}");
        assert_eq!(visible_width(&row), 10);
        assert_eq!(visible_width(&fit_width("abcdefgh\tz", 10, "")), 10);
    }

    #[test]
    fn wrap_ansi_line_breaks_at_word_boundaries() {
        let s = "Merhaba Efendim paneli pırıl pırıl oturmuş durumda";
        let wrapped = wrap_ansi_line(s, 22);
        assert!(wrapped.len() >= 2);
        for l in &wrapped {
            assert!(visible_width(l) <= 22);
        }
        // Must not slice "paneli" mid-word.
        let clean0 = crate::hud::toolcard::sanitize(&wrapped[0]);
        assert!(!clean0.ends_with("pa"));
        assert!(wrapped.iter().any(|l| l.contains("paneli")));
    }

    #[test]
    fn composer_shows_queue_badge_and_preview_while_busy() {
        crate::clear_queued_messages();
        crate::clear_steer_messages();
        crate::push_queued_message("sonraki görev kontrolü".to_string());
        let meta = FullScreenMeta {
            model_key: "gemini".to_string(),
            ..Default::default()
        };
        let empty: Vec<char> = Vec::new();
        let view = ComposerView {
            chars: &empty,
            cursor_pos: 0,
            selection: None,
            suggestions: &[],
            suggestion_idx: None,
            busy_label: Some("Düşünce akışı"),
            busy_elapsed_secs: Some(5.0),
            queued_count: 1,
            steer_mode: None,
        };
        let (lines, cur_row, _) = build_composer(&meta, &view, 90);
        crate::clear_queued_messages();
        for l in &lines {
            assert_eq!(visible_width(l), 90);
        }
        // Row 0 is the queue preview strip above the composer top border; cursor shifts to row 2.
        assert!(lines[0].contains("sonraki görev kontrolü"));
        assert!(lines[1].contains("📥"));
        assert_eq!(cur_row, 2);
    }

    #[test]
    fn scrollbar_click_and_drag_updates_scroll_offset() {
        LAST_BODY_HEIGHT.store(21, Ordering::Relaxed);
        MAX_SCROLL_OFFSET.store(100, Ordering::Relaxed);
        SCROLLBAR_COL.store(100, Ordering::Relaxed);
        SCROLL_OFFSET.store(0, Ordering::Relaxed);
        SCROLLBAR_DRAGGING.store(false, Ordering::Relaxed);

        // Parse drag & release SGR events
        let (_, drag_ev) = parse_sgr_mouse_event(b"\x1b[<32;100;13M").unwrap();
        assert_eq!(drag_ev, SgrMouseEvent::LeftDrag { col: 100, row: 13 });
        let (_, rel_ev) = parse_sgr_mouse_event(b"\x1b[<0;100;13m").unwrap();
        assert_eq!(
            rel_ev,
            SgrMouseEvent::LeftRelease {
                col: 100,
                row: 13,
                plain: true
            }
        );
        // Modified click (Shift = bit 4) must set plain = false so terminal handles it natively
        let (_, mod_ev) = parse_sgr_mouse_event(b"\x1b[<4;10;5M").unwrap();
        assert_eq!(
            mod_ev,
            SgrMouseEvent::LeftClick {
                col: 10,
                row: 5,
                plain: false
            }
        );

        // Click top of scrollbar (row 3) -> jumps to max_off (100)
        assert!(handle_scrollbar_mouse(SgrMouseEvent::LeftClick {
            col: 100,
            row: 3,
            plain: true
        }));
        assert_eq!(current_scroll_offset(), 100);

        // Drag to middle of scrollbar (row 13 -> rel=10 of 20 -> 50%)
        assert!(handle_scrollbar_mouse(SgrMouseEvent::LeftDrag {
            col: 50,
            row: 13
        }));
        assert_eq!(current_scroll_offset(), 50);

        // Drag to bottom (row 23 -> rel=20 of 20 -> 0)
        assert!(handle_scrollbar_mouse(SgrMouseEvent::LeftDrag {
            col: 50,
            row: 23
        }));
        assert_eq!(current_scroll_offset(), 0);

        // Release stops drag
        assert!(handle_scrollbar_mouse(SgrMouseEvent::LeftRelease {
            col: 50,
            row: 23,
            plain: true
        }));
        assert!(!handle_scrollbar_mouse(SgrMouseEvent::LeftDrag {
            col: 50,
            row: 3
        }));
        SCROLLBAR_COL.store(0, Ordering::Relaxed);
    }

    #[test]
    fn live_markdown_uses_the_same_renderer_as_committed_messages() {
        let md = "## Başlık\n\n```text\nMerhaba\n```\n";
        let live = render_live_markdown_lines(md, 80);
        let committed = render_chat_markdown_lines(md.trim(), 80);
        assert_eq!(live, committed);
        let joined = live.join("\n");
        assert!(!joined.contains("```"), "raw fence leaked: {joined}");
        assert!(joined.contains('╭'), "expected box frame: {joined}");
    }

    #[test]
    fn live_transcript_keeps_ansi_and_markdown_in_emission_order() {
        let mut tr = LiveTranscript::default();
        tr.push_ansi_line("header".into());
        tr.partial.push_str("half");
        tr.push_markdown("```text\nMerhaba");
        tr.push_ansi_line("after".into());
        assert!(
            matches!(tr.segments.first(), Some(LiveSegment::Ansi(lines)) if lines == &vec!["header".to_string(), "half".to_string()]),
            "partial ANSI line must be flushed before the markdown segment"
        );
        assert!(
            matches!(tr.segments.get(1), Some(LiveSegment::Markdown(md)) if md == "```text\nMerhaba"),
            "markdown segment must keep raw text for the shared renderer"
        );
        assert!(
            matches!(tr.segments.get(2), Some(LiveSegment::Ansi(lines)) if lines == &vec!["after".to_string()]),
            "chrome emitted after streaming content must stay after it"
        );
    }

    /// Golden frame test: one representative conversation (H2 heading, bold, inline code, plain
    /// and highlighted code blocks, table, quote, list) must render to the checked-in snapshot
    /// with no raw markdown syntax leaking. Regenerate with `SPAVN_UPDATE_SNAPSHOT=1`.
    #[test]
    fn representative_chat_frame_matches_golden_snapshot() {
        let messages = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("Merhaba, bir markdown örneği göster"),
            ChatMessage {
                role: "assistant".to_string(),
                content: Some(
                    "## Başlık\n\n**Kalın** ve `satır içi kod`.\n\n```text\nMerhaba dünya\n```\n\n```rust\nfn main() {}\n```\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n> Alıntı satırı\n\n- Birinci madde\n- İkinci madde".to_string(),
                ),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                thought_signature: None,
                reasoning_content: None,
            },
        ];
        let rows = build_chat_lines(&messages, 72);
        let agent = agent_display_name();
        let actual = rows
            .iter()
            .map(|r| {
                let s = super::super::menus::strip_ansi(r).replace(&agent, "<agent>");
                if let Some((prefix, _)) = s.split_once("✦ <agent> ─") {
                    format!("{prefix}✦ <agent> <rule>")
                } else {
                    s
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/snapshots/chat_frame.txt"
        );
        if std::env::var_os("SPAVN_UPDATE_SNAPSHOT").is_some() {
            std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
            std::fs::write(path, format!("{}\n", actual.trim_end())).unwrap();
        }
        let expected = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/snapshots/chat_frame.txt"
        ))
        .replace("\r\n", "\n");
        assert_eq!(
            actual.trim_end(),
            expected.trim_end(),
            "chat frame drifted from tests/snapshots/chat_frame.txt"
        );
    }

    #[test]
    fn collect_viewport_messages_keeps_earlier_turns_past_tool_messages() {
        let mut msgs = vec![ChatMessage::system("sys")];
        msgs.push(ChatMessage::user("first turn question"));
        let mut first_ans = ChatMessage::user("first turn answer");
        first_ans.role = "assistant".to_string();
        msgs.push(first_ans);
        // Simulate 60 bulky tool messages in between (previously wiped out turn 1!)
        for i in 0..60 {
            let mut t = ChatMessage::user(format!("tool output {i}"));
            t.role = "tool".to_string();
            msgs.push(t);
        }
        msgs.push(ChatMessage::user("latest turn"));
        let collected = collect_viewport_messages(&msgs);
        assert_eq!(collected.len(), 3);
        assert_eq!(collected[0].content.as_deref(), Some("first turn question"));
        assert_eq!(collected[2].content.as_deref(), Some("latest turn"));
    }

    #[test]
    fn selection_follows_the_text_and_spans_more_than_one_screen() {
        let lines: Vec<String> = (0..100).map(|i| format!("row {i}")).collect();
        // Pressed on screen row 5 while the view starts at transcript line 40.
        let at_press = ViewGeom {
            body_h: 20,
            text_w: 80,
            start: 40,
        };
        let anchor = (10, at_press.content_row(5));
        // Dragged to the top edge after scrolling 20 lines up: the view now starts at line 20.
        let scrolled = ViewGeom {
            start: start_after_scroll(40, 0, 20),
            ..at_press
        };
        assert_eq!(scrolled.start, 20);
        let focus = (1, scrolled.edge_row(-1));
        let text = extract_selected_text(&lines, anchor, focus);
        let got: Vec<&str> = text.lines().collect();
        assert_eq!(got.first(), Some(&"row 20"), "{text}");
        assert_eq!(got.last(), Some(&"row 42"), "{text}");
        assert_eq!(got.len(), 23);

        // Downward drag past the bottom edge selects through the end of the revealed line.
        let down_anchor = (1, scrolled.edge_row(-1));
        let down_focus = (at_press.text_w, at_press.edge_row(1));
        let down_text = extract_selected_text(&lines, down_anchor, down_focus);
        let down_lines: Vec<&str> = down_text.lines().collect();
        assert_eq!(down_lines.first(), Some(&"row 20"), "{down_text}");
        assert_eq!(down_lines.last(), Some(&"row 59"), "{down_text}");
        assert_eq!(down_lines.len(), 40);
    }

    #[test]
    fn drag_edge_and_clamp_cover_the_viewport_borders() {
        let g = ViewGeom {
            body_h: 10,
            text_w: 50,
            start: 7,
        };
        assert_eq!(
            (g.edge(2), g.edge(3), g.edge(12), g.edge(13)),
            (-1, 0, 0, 1)
        );
        assert_eq!(g.clamp(90, 1), (50, 3));
        assert_eq!(g.clamp(0, 99), (1, 12));
        assert_eq!(g.edge_row(-1), 3 + 7);
        assert_eq!(g.edge_row(1), 12 + 7);
        assert!(g.in_body(50, 12) && !g.in_body(51, 12) && !g.in_body(1, 13));
        // Scrolling back down moves the start towards the newest text, never below zero.
        assert_eq!(start_after_scroll(20, 20, 0), 40);
        assert_eq!(start_after_scroll(1, 0, 5), 0);
    }

    #[test]
    fn extract_selected_text_and_osc8_hit_test() {
        let rows = vec![
            "  \x1b[1mHello\x1b[0m \x1b]8;;https://spavn.dev\x07SPAVN\x1b]8;;\x07 world"
                .to_string(),
            "  second line here".to_string(),
        ];
        // Single-row drag selection over "Hello SPAVN" (cols 3..=13 on row 3)
        let s1 = extract_selected_text(&rows, (3, 3), (13, 3));
        assert_eq!(s1, "Hello SPAVN");
        // Multi-row reverse drag (bottom-right to top-left)
        let s2 = extract_selected_text(&rows, (8, 4), (9, 3));
        assert_eq!(s2, "SPAVN world\n  second");
        // OSC 8 link span detection on row 0 ("SPAVN" is cols 9..=13)
        let links = extract_osc8_links_in_row(&rows[0]);
        assert_eq!(links, vec![(9, 13, "https://spavn.dev".to_string())]);
    }

    #[test]
    fn markdown_osc8_links_survive_chat_wrap_and_fit_width() {
        let mut msg = ChatMessage::user(
            "Check [Shop](https://example.com/search?query=laptop%20pro&sort=price) and https://spavn.dev/docs\n\n| Site | Link |\n| --- | --- |\n| Demo | [Go](https://example.org/sr?q=laptop%20m4&sst=PRICE_BY_ASC) |",
        );
        msg.role = "assistant".to_string();
        let msgs = vec![msg];
        let lines = build_chat_lines(&msgs, 100);
        let joined: String = lines
            .iter()
            .map(|l| fit_width(l, 100, ""))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("\x1b]8;;https://example.com/search?query=laptop%20pro&sort=price\x07")
        );
        assert!(joined.contains("\x1b]8;;https://spavn.dev/docs\x07"));
        assert!(
            joined.contains("\x1b]8;;https://example.org/sr?q=laptop%20m4&sst=PRICE_BY_ASC\x07")
        );
    }
}
