//! Differential terminal frame renderer with synchronized output (`\x1b[?2026h` / `\x1b[?2026l`).
//!
//! Instead of erasing and repainting every dock row on every keystroke, `FrameRenderer` tracks the
//! previously emitted frame lines and terminal width, and computes minimal row-diff updates when
//! height and width are unchanged. On first draw, resize (SIGWINCH), or height change it falls
//! back to a clean full repaint wrapped in the same synchronized update block.

/// Synchronized output begin (DEC private mode 2026 — supported by iTerm2, Ghostty, WezTerm, Kitty).
pub const SYNC_START: &str = "\x1b[?2026h";
/// Synchronized output end.
pub const SYNC_END: &str = "\x1b[?2026l";
/// Enter alternate screen buffer (DEC private mode 1049).
pub const ALT_ENTER: &str = "\x1b[?1049h";
/// Leave alternate screen buffer (DEC private mode 1049).
pub const ALT_LEAVE: &str = "\x1b[?1049l";

/// Minimum frame interval while drag-resizing on the borrowed alternate screen (~60fps).
pub const RESIZE_FRAME_INTERVAL_MS: u64 = 16;
/// Quiet window after the last resize event before leaving the alternate screen and rebuilding once.
pub const RESIZE_SETTLE_MS: u64 = 120;

/// Returns whether active drag-resizing should borrow the alternate screen buffer.
///
/// Mirrors OMP's terminal guard: Warp re-emits synthetic `SIGWINCH` on `?1049h`/`?1049l`,
/// so Warp defaults to in-place settled repaints unless overridden via `SPAVN_RESIZE_IN_PLACE=0`.
pub fn should_borrow_alt_screen() -> bool {
    if let Ok(val) = std::env::var("SPAVN_RESIZE_IN_PLACE") {
        let v = val.trim();
        if v == "1" || v.eq_ignore_ascii_case("true") {
            return false;
        }
        if v == "0" || v.eq_ignore_ascii_case("false") {
            return true;
        }
    }
    let term_prog = std::env::var("TERM_PROGRAM").unwrap_or_default();
    let lc_term = std::env::var("LC_TERMINAL").unwrap_or_default();
    !(term_prog == "WarpTerminal" || lc_term == "WarpTerminal")
}

/// Drop guard ensuring the terminal never stays stranded in the alternate screen on early exit/panic.
#[derive(Debug, Default)]
pub struct AltScreenGuard {
    active: bool,
}

impl AltScreenGuard {
    pub fn new() -> Self {
        Self { active: false }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn enter(&mut self) {
        if !self.active {
            print!("{}", ALT_ENTER);
            self.active = true;
        }
    }

    pub fn leave(&mut self) {
        if self.active {
            print!("{}", ALT_LEAVE);
            self.active = false;
        }
    }
}

impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        if self.active {
            use std::io::Write;
            print!("{}\x1b[?2026l\x1b[?25h", ALT_LEAVE);
            let _ = std::io::stdout().flush();
            self.active = false;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeAction {
    None,
    /// First size change of a burst: blank live dock on normal screen, enter alt buffer, paint viewport tail.
    BeginBorrow,
    /// Subsequent size change within a burst (throttled to ~60fps): repaint viewport tail on alt buffer.
    PaintBorrow,
    /// Coalesced within the 16ms frame budget (skip redundant paint).
    Coalesce,
    /// In-place mode (e.g. Warp): re-arm settle timer without borrowing alt buffer.
    DeferInPlace,
    /// Burst went quiet (or user typed a key): optionally leave alt buffer and rebuild main screen once.
    Settle {
        leave_alt: bool,
    },
}

/// OMP-style resize burst state machine: borrows the alternate screen once for the whole drag
/// gesture, paints O(viewport) tail frames at 60fps with zero scrollback churn, then leaves the
/// alternate screen and rebuilds the normal transcript exactly once after a quiet window.
#[derive(Debug, Clone)]
pub struct ResizeBurst {
    active: bool,
    borrowed_alt: bool,
    last_event_at: std::time::Instant,
    last_draw_at: std::time::Instant,
}

impl Default for ResizeBurst {
    fn default() -> Self {
        Self::new()
    }
}

impl ResizeBurst {
    pub fn new() -> Self {
        let now = std::time::Instant::now();
        Self {
            active: false,
            borrowed_alt: false,
            last_event_at: now,
            last_draw_at: now,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn on_size_changed(&mut self, now: std::time::Instant, allow_borrow: bool) -> ResizeAction {
        if !self.active {
            self.active = true;
            self.borrowed_alt = allow_borrow;
            self.last_event_at = now;
            self.last_draw_at = now;
            return if allow_borrow {
                ResizeAction::BeginBorrow
            } else {
                ResizeAction::DeferInPlace
            };
        }
        self.last_event_at = now;
        if !self.borrowed_alt {
            return ResizeAction::DeferInPlace;
        }
        if now.saturating_duration_since(self.last_draw_at)
            >= std::time::Duration::from_millis(RESIZE_FRAME_INTERVAL_MS)
        {
            self.last_draw_at = now;
            ResizeAction::PaintBorrow
        } else {
            ResizeAction::Coalesce
        }
    }

    pub fn poll_settle(&mut self, now: std::time::Instant, force: bool) -> ResizeAction {
        if !self.active {
            return ResizeAction::None;
        }
        if force
            || now.saturating_duration_since(self.last_event_at)
                >= std::time::Duration::from_millis(RESIZE_SETTLE_MS)
        {
            self.active = false;
            let leave_alt = std::mem::take(&mut self.borrowed_alt);
            return ResizeAction::Settle { leave_alt };
        }
        ResizeAction::None
    }
}

#[derive(Debug, Default, Clone)]
pub struct FrameRenderer {
    prev_lines: Vec<String>,
    prev_width: usize,
}

impl FrameRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Invalidates cached state (call after erasing the dock or scrolling external output).
    pub fn reset(&mut self) {
        self.prev_lines.clear();
        self.prev_width = 0;
    }

    /// Computes a minimal ANSI update string to transition from the previously rendered frame
    /// to `next_lines` at terminal `width`.
    ///
    /// Returns `None` if a full redraw is required (first draw, width change / SIGWINCH, or
    /// frame height change), updating internal state to `next_lines` in both cases.
    /// Returns `Some(String)` containing either an empty string (zero changes — nothing to write)
    /// or a synchronized row-diff sequence starting from the top-left of the frame block
    /// (caller positions cursor at row 0 of the frame before writing, or uses `diff_from_cursor`).
    pub fn diff_same_height(&mut self, next_lines: &[String], width: usize) -> Option<String> {
        if self.prev_width != width
            || self.prev_lines.len() != next_lines.len()
            || next_lines.is_empty()
        {
            self.prev_lines = next_lines.to_vec();
            self.prev_width = width;
            return None;
        }

        let mut changed_indices = Vec::new();
        for (idx, (old, new)) in self.prev_lines.iter().zip(next_lines.iter()).enumerate() {
            if old != new {
                changed_indices.push(idx);
            }
        }

        if changed_indices.is_empty() {
            return Some(String::new());
        }

        let mut out = String::with_capacity(changed_indices.len() * 64 + 32);
        let mut cur_row: usize = 0;
        for &row in &changed_indices {
            if row > cur_row {
                let down = row - cur_row;
                out.push_str(&format!("\x1b[{}B", down));
                cur_row = row;
            }
            out.push_str("\r\x1b[2K");
            out.push_str(&next_lines[row]);
        }
        // Move cursor back to the last row of the frame so subsequent relative positioning
        // matches the full-redraw invariant.
        let last_row = next_lines.len().saturating_sub(1);
        if last_row > cur_row {
            out.push_str(&format!("\x1b[{}B", last_row - cur_row));
        }

        self.prev_lines = next_lines.to_vec();
        self.prev_width = width;
        Some(out)
    }

    /// Records a full frame that was just rendered externally so subsequent identical or
    /// single-row edits can use `diff_same_height`.
    pub fn record_full(&mut self, lines: &[String], width: usize) {
        self.prev_lines = lines.to_vec();
        self.prev_width = width;
    }

    pub fn last_width(&self) -> usize {
        self.prev_width
    }

    pub fn last_height(&self) -> usize {
        self.prev_lines.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_frames_emit_zero_bytes() {
        let mut r = FrameRenderer::new();
        let f = vec!["top".to_string(), "mid".to_string(), "bot".to_string()];
        assert!(r.diff_same_height(&f, 80).is_none());
        let diff = r.diff_same_height(&f, 80).expect("same height");
        assert!(diff.is_empty(), "expected 0 bytes, got {:?}", diff);
    }

    #[test]
    fn single_row_change_updates_only_changed_row() {
        let mut r = FrameRenderer::new();
        let f1 = vec!["top".to_string(), "input a".to_string(), "bot".to_string()];
        r.record_full(&f1, 80);

        let f2 = vec!["top".to_string(), "input ab".to_string(), "bot".to_string()];
        let diff = r.diff_same_height(&f2, 80).expect("row diff");
        assert!(diff.contains("input ab"), "diff: {:?}", diff);
        assert!(!diff.contains("top"), "unchanged row 0 must not repaint");
        assert!(!diff.contains("bot"), "unchanged row 2 must not repaint");
    }

    #[test]
    fn width_change_or_height_change_triggers_full_reflow() {
        let mut r = FrameRenderer::new();
        let f1 = vec!["a".to_string(), "b".to_string()];
        r.record_full(&f1, 80);

        // SIGWINCH width change -> None (full reflow)
        assert!(r.diff_same_height(&f1, 100).is_none());
        assert_eq!(r.last_width(), 100);

        // Height shrink -> None (full reflow)
        let f2 = vec!["a".to_string()];
        assert!(r.diff_same_height(&f2, 100).is_none());
        assert_eq!(r.last_height(), 1);
    }

    #[test]
    fn resize_burst_borrows_once_paints_at_60fps_and_settles_once() {
        let mut burst = ResizeBurst::new();
        let t0 = std::time::Instant::now();
        assert_eq!(burst.on_size_changed(t0, true), ResizeAction::BeginBorrow);
        assert!(burst.is_active());

        // Within 16ms budget -> coalesced
        let t1 = t0 + std::time::Duration::from_millis(5);
        assert_eq!(burst.on_size_changed(t1, true), ResizeAction::Coalesce);

        // Past 16ms -> repaints on borrowed alt screen without re-entering
        let t2 = t0 + std::time::Duration::from_millis(20);
        assert_eq!(burst.on_size_changed(t2, true), ResizeAction::PaintBorrow);

        // Before 120ms quiet window -> stays borrowed
        let t3 = t2 + std::time::Duration::from_millis(60);
        assert_eq!(burst.poll_settle(t3, false), ResizeAction::None);

        // After 120ms quiet window -> leaves alt screen and settles once
        let t4 = t2 + std::time::Duration::from_millis(130);
        assert_eq!(
            burst.poll_settle(t4, false),
            ResizeAction::Settle { leave_alt: true }
        );
        assert!(!burst.is_active());
        assert_eq!(burst.poll_settle(t4, false), ResizeAction::None);
    }

    #[test]
    fn resize_burst_in_place_mode_never_borrows_alt_screen() {
        let mut burst = ResizeBurst::new();
        let t0 = std::time::Instant::now();
        assert_eq!(burst.on_size_changed(t0, false), ResizeAction::DeferInPlace);
        let t1 = t0 + std::time::Duration::from_millis(25);
        assert_eq!(burst.on_size_changed(t1, false), ResizeAction::DeferInPlace);
        let t2 = t1 + std::time::Duration::from_millis(150);
        assert_eq!(
            burst.poll_settle(t2, false),
            ResizeAction::Settle { leave_alt: false }
        );
    }

    #[test]
    fn resize_burst_force_settle_exits_alt_immediately_on_keypress() {
        let mut burst = ResizeBurst::new();
        let t0 = std::time::Instant::now();
        assert_eq!(burst.on_size_changed(t0, true), ResizeAction::BeginBorrow);
        assert_eq!(
            burst.poll_settle(t0 + std::time::Duration::from_millis(10), true),
            ResizeAction::Settle { leave_alt: true }
        );
        assert!(!burst.is_active());
    }
}
