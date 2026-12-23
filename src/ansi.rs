//! Pure text/ANSI geometry primitives.
//!
//! Everything in this module is a total function over its inputs: no terminal access, no
//! global state, no I/O. That keeps the width math and the dock geometry unit-testable,
//! which is exactly where the "prompt jumps into the scrollback" class of bugs used to hide.

pub const CYAN: &str = "\x1b[36m";
pub const GREEN: &str = "\x1b[32m";
pub const YELLOW: &str = "\x1b[33m";
pub const RED: &str = "\x1b[31m";
pub const MAGENTA: &str = "\x1b[35m";
pub const DIM: &str = "\x1b[2m";
pub const BOLD: &str = "\x1b[1m";
pub const RESET: &str = "\x1b[0m";

/// Cells a tab occupies; `truncate_ansi_to_width` expands tabs to exactly this many spaces.
const TAB_CELLS: usize = 4;

/// Terminal cell width of a single char: 0 for combining/zero-width, 2 for CJK/emoji, else 1.
pub fn char_display_width(ch: char) -> usize {
    let u = ch as u32;
    if ch == '\t' {
        return TAB_CELLS;
    }
    if u == 0xFE0F
        || u == 0x200D
        || u < 32
        || u == 0x7F
        || (0x0300..=0x036F).contains(&u)
        || (0x1AB0..=0x1AFF).contains(&u)
        || (0x20D0..=0x20FF).contains(&u)
        || (0xFE20..=0xFE2F).contains(&u)
    {
        return 0;
    }
    // Common single-cell UI dingbats inside 0x2600..=0x27BF (rendered 1-col in terminals).
    if matches!(
        u,
        0x2605 | 0x2606 | 0x2713..=0x2718 | 0x2726 | 0x2727 | 0x276E | 0x276F
    ) {
        return 1;
    }
    if (0x1F300..=0x1FAFF).contains(&u)
        || (0x2600..=0x27BF).contains(&u)
        || matches!(u, 0x231A..=0x231B | 0x23E9..=0x23F3 | 0x23F8..=0x23FA)
        || (0x2B00..=0x2BFF).contains(&u)
        || (0x1100..=0x115F).contains(&u)
        || (0x2E80..=0x9FFF).contains(&u)
    {
        return 2;
    }
    1
}

/// Printable cell width of `s`, ignoring ANSI escape sequences.
pub fn visible_width(s: &str) -> usize {
    let mut used = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            skip_escape(&mut chars);
            continue;
        }
        used += char_display_width(ch);
    }
    used
}

pub(crate) fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    if let Some(&next_c) = chars.peek() {
        if next_c == '[' {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else if matches!(next_c, ']' | '_' | 'P' | '^' | 'X') {
            // OSC/APC/DCS/PM/SOS sequences (e.g. OSC 8 links, Kitty graphics `\x1b_G...\x1b\\`):
            // zero printable width until ST (`\x1b\\`) or BEL (`\x07`).
            chars.next();
            while let Some(c) = chars.next() {
                if c == '\x07' {
                    break;
                }
                if c == '\x1b' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        } else {
            chars.next();
        }
    }
}

/// Percent-encodes a filesystem path for use inside a `file://` URI (RFC 8089 / RFC 3986).
///
/// Unreserved ASCII characters (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`) and `/` stay literal;
/// spaces, `#`, `?`, `%`, brackets, and non-ASCII UTF-8 bytes are percent-encoded so terminals
/// (iTerm2, WezTerm, Ghostty, Terminal.app) never truncate or mis-open paths with spaces or Unicode.
pub fn percent_encode_file_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Lexically resolves `.` and `..` path components without hitting the filesystem.
fn normalize_path_lexical(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Extracts `(clean_path, optional_start_line)` from path references such as:
/// - `src/main.rs:42`
/// - `src/main.rs:42-80`
/// - `src/main.rs:42:10`
/// - `src/main.rs:42,90-100`
/// - `src/main.rs#L42` / `src/main.rs#L42-L80`
pub fn parse_file_path_and_line(raw: &str) -> (&str, Option<usize>) {
    let s = raw.trim();
    if let Some((base, frag)) = s.rsplit_once("#L") {
        let digits: String = frag.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !base.is_empty() && !digits.is_empty() {
            if let Ok(line) = digits.parse::<usize>() {
                if line > 0 {
                    return (base, Some(line));
                }
            }
        }
    }
    // Check `:line`, `:line:col`, `:start-end`, `:start-end,more`
    if let Some(colon) = s.rfind(':') {
        let base = &s[..colon];
        let suffix = &s[colon + 1..];
        if !base.is_empty() && !suffix.is_empty() {
            // Handle `path:line:col` where both trailing segments are digits.
            if suffix.bytes().all(|b| b.is_ascii_digit()) {
                if let Some(prev_colon) = base.rfind(':') {
                    let prev_seg = &base[prev_colon + 1..];
                    if !base[..prev_colon].is_empty()
                        && !prev_seg.is_empty()
                        && prev_seg.bytes().all(|b| b.is_ascii_digit())
                    {
                        if let Ok(line) = prev_seg.parse::<usize>() {
                            if line > 0 {
                                return (&base[..prev_colon], Some(line));
                            }
                        }
                    }
                }
            }
            let first_seg = suffix.split(',').next().unwrap_or("");
            let (s_part, e_part) = first_seg.split_once('-').unwrap_or((first_seg, first_seg));
            if !s_part.is_empty()
                && s_part.bytes().all(|b| b.is_ascii_digit())
                && (e_part.is_empty() || e_part.bytes().all(|b| b.is_ascii_digit()))
            {
                if let Ok(line) = s_part.parse::<usize>() {
                    if line > 0 {
                        return (base, Some(line));
                    }
                }
            }
        }
    }
    (s, None)
}

/// Resolves a local file path (expanding `~/` and normalizing `.`/`..`) into a percent-encoded
/// `file:///...` URI (with optional `#L<line>` fragment).
pub fn file_path_to_uri(path: &str, line: Option<usize>) -> Option<String> {
    let clean_raw = path.trim();
    if clean_raw.is_empty()
        || clean_raw.contains("://")
        || clean_raw.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let (clean, parsed_line) = parse_file_path_and_line(clean_raw);
    if clean.is_empty() {
        return None;
    }
    let abs = if clean.starts_with('/') {
        std::path::PathBuf::from(clean)
    } else if let Some(rest) = clean.strip_prefix("~/") {
        crate::config::home_dir().join(rest)
    } else if clean == "~" {
        crate::config::home_dir()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(clean)
    };
    let norm = normalize_path_lexical(&abs);
    let norm_slash = norm.to_string_lossy().replace('\\', "/");
    let uri_path = if norm_slash.starts_with('/') {
        norm_slash
    } else {
        format!("/{}", norm_slash)
    };
    let encoded = percent_encode_file_path(&uri_path);
    let frag = line
        .or(parsed_line)
        .filter(|&l| l > 0)
        .map(|l| format!("#L{}", l))
        .unwrap_or_default();
    Some(format!("file://{}{}", encoded, frag))
}

/// Resolves an arbitrary markdown link target (either `http(s)://`/`file://`/`mailto:` or a
/// local relative/absolute file path) into a validated OSC 8 target URI.
pub fn resolve_osc8_target(target: &str) -> Option<String> {
    let clean = target.trim();
    if clean.is_empty() || clean.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let lower = clean.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
        || lower.starts_with("mailto:")
    {
        // Reject whitespace in external URLs (encode spaces defensively).
        if clean.contains(' ') {
            Some(clean.replace(' ', "%20"))
        } else {
            Some(clean.to_string())
        }
    } else if clean.contains("://") || clean.starts_with('#') {
        None
    } else {
        file_path_to_uri(clean, None)
    }
}

/// Wraps `display` in an arbitrary OSC 8 hyperlink (`\x1b]8;;<url>\x07<display>\x1b]8;;\x07`).
pub fn osc8_link(url: &str, display: &str) -> String {
    let clean = url.trim();
    if clean.is_empty() || clean.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return display.to_string();
    }
    let lower = clean.to_ascii_lowercase();
    if !(lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
        || lower.starts_with("mailto:"))
    {
        return display.to_string();
    }
    format!("\x1b]8;;{}\x07{}\x1b]8;;\x07", clean, display)
}

/// Returns the active `(osc8_open_seq, sgr_restore_seq)` left open at the end of `s`.
///
/// Used when word-wrapping a styled or hyperlinked terminal line so the upper line can cleanly
/// close any open OSC 8 hyperlink (`\x1b]8;;\x07`) before `\x1b[0m\n` and the continuation line
/// can reopen the exact same hyperlink and SGR styling after its indent prefix.
pub fn trailing_ansi_state(s: &str) -> (Option<String>, String) {
    let mut osc8_open: Option<String> = None;
    let mut sgr_buf = String::new();
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                let mut params = String::new();
                let mut final_c = '\0';
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        final_c = c;
                        break;
                    }
                    params.push(c);
                }
                if final_c == 'm' {
                    if params.is_empty() || params == "0" {
                        sgr_buf.clear();
                    } else {
                        sgr_buf.push_str("\x1b[");
                        sgr_buf.push_str(&params);
                        sgr_buf.push('m');
                    }
                }
            }
            Some(']' | '_' | 'P' | '^' | 'X') => {
                let is_osc = chars.next() == Some(']');
                let mut body = String::new();
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                    if is_osc {
                        body.push(c);
                    }
                }
                if is_osc {
                    if let Some(rest) = body.strip_prefix("8;") {
                        if let Some((_, uri)) = rest.split_once(';') {
                            if uri.is_empty() {
                                osc8_open = None;
                            } else {
                                osc8_open = Some(format!("\x1b]{}\x07", body));
                            }
                        }
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    (osc8_open, sgr_buf)
}

/// Wraps `display` in an OSC 8 terminal hyperlink (`file:///abs/path#L<line>`) when `path`
/// resolves to a local path. Because `skip_escape` and `truncate_ansi_to_width` treat OSC
/// sequences as zero-width, wrapping does not alter layout math.
pub fn osc8_file_link(path: &str, line: Option<usize>, display: &str) -> String {
    let Some(uri) = file_path_to_uri(path, line) else {
        return display.to_string();
    };
    format!("\x1b]8;;{}\x07{}\x1b]8;;\x07", uri, display)
}

/// Renders a clickable, underlined-cyan OSC 8 link and restores `restore_style` afterward.
pub fn osc8_styled_link(target: &str, display: &str, restore_style: &str) -> String {
    let Some(uri) = resolve_osc8_target(target) else {
        return display.to_string();
    };
    format!(
        "\x1b]8;;{}\x07\x1b[4;36m{}\x1b[24;39m\x1b]8;;\x07{}",
        uri, display, restore_style
    )
}

/// Truncates `s` to at most `max_cols` printable cells, preserving any escape sequences it
/// walks past and always terminating the result with a `RESET`.
pub fn truncate_ansi_to_width(s: &str, max_cols: usize) -> (String, usize) {
    let mut out = String::with_capacity(s.len());
    let mut used = 0usize;
    let mut chars = s.chars().peekable();
    let mut in_osc8 = false;
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            out.push(ch);
            if let Some(&next_c) = chars.peek() {
                if next_c == '[' {
                    if let Some(c) = chars.next() {
                        out.push(c);
                    }
                    for c in chars.by_ref() {
                        out.push(c);
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                } else if matches!(next_c, ']' | '_' | 'P' | '^' | 'X') {
                    let is_osc = next_c == ']';
                    if let Some(c) = chars.next() {
                        out.push(c);
                    }
                    let mut osc_body = String::new();
                    while let Some(c) = chars.next() {
                        out.push(c);
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            if let Some(st) = chars.next() {
                                out.push(st);
                            }
                            break;
                        }
                        if is_osc {
                            osc_body.push(c);
                        }
                    }
                    if is_osc {
                        if let Some(rest) = osc_body.strip_prefix("8;") {
                            if let Some((_, uri)) = rest.split_once(';') {
                                in_osc8 = !uri.is_empty();
                            }
                        }
                    }
                } else if let Some(c) = chars.next() {
                    out.push(c);
                }
            }
            continue;
        }
        let ch = if ch == '\n' || ch == '\r' { ' ' } else { ch };
        // Raw C0 controls (tab, backspace, VT, FF) move the real cursor, so a row that measures
        // as fitting would still paint over its neighbours. Expand tabs and drop the rest.
        if ch == '\t' {
            let n = TAB_CELLS.min(max_cols - used);
            out.push_str(&" ".repeat(n));
            used += n;
            if n < TAB_CELLS {
                break;
            }
            continue;
        }
        if ch.is_ascii_control() {
            continue;
        }
        let w = char_display_width(ch);
        if used + w > max_cols {
            break;
        }
        used += w;
        out.push(ch);
    }
    if in_osc8 {
        out.push_str("\x1b]8;;\x07");
    }
    out.push_str(RESET);
    (out, used)
}

/// Like `truncate_ansi_to_width`, but reserves one cell for a trailing `…` whenever anything
/// is actually cut, so a clipped card header reads as clipped instead of as a line that simply
/// stops mid-word (a `bash` command showed as a bare `cd` looked like a failed tool call).
pub fn truncate_ansi_to_width_ellipsis(s: &str, max_cols: usize) -> (String, usize) {
    if max_cols < 2 || visible_width(s) <= max_cols {
        return truncate_ansi_to_width(s, max_cols);
    }
    let (head, used) = truncate_ansi_to_width(s, max_cols - 1);
    let mut out = head;
    if out.ends_with(RESET) {
        out.truncate(out.len() - RESET.len());
    }
    out.push('…');
    out.push_str(RESET);
    (out, used + 1)
}

/// Like `truncate_ansi_to_width_ellipsis`, but keeps both ends of the line.
///
/// A tool header is `… ⚡ bash [local] cd ~/apps/spavn-cli && cargo test`: cutting from the
/// right hides the only part that says what the command does, leaving a bare `cd <path>`.
/// So the middle goes and the tail survives. Colour codes make a backwards scan unsafe, so an
/// escaped string falls back to head-only truncation.
pub fn truncate_ansi_to_width_middle(s: &str, max_cols: usize) -> (String, usize) {
    let total = visible_width(s);
    if total <= max_cols || s.contains('\x1b') {
        return truncate_ansi_to_width_ellipsis(s, max_cols);
    }
    if max_cols <= 1 {
        return (format!("…{RESET}"), 1);
    }
    let budget = max_cols - 1;
    let (head, head_w) = plain_head(s, budget / 2);
    let (tail, tail_w) = plain_tail(s, budget - budget / 2);
    (format!("{head}…{tail}{RESET}"), head_w + 1 + tail_w)
}

/// Longest prefix of `s` that fits in `max_cols` printable cells, plus the width it uses.
fn plain_head(s: &str, max_cols: usize) -> (&str, usize) {
    let mut used = 0usize;
    for (i, ch) in s.char_indices() {
        let w = char_display_width(ch);
        if used + w > max_cols {
            return (&s[..i], used);
        }
        used += w;
    }
    (s, used)
}

/// Longest suffix of `s` that fits in `max_cols` printable cells, plus the width it uses.
fn plain_tail(s: &str, max_cols: usize) -> (&str, usize) {
    let mut used = 0usize;
    let mut start = s.len();
    for (i, ch) in s.char_indices().rev() {
        let w = char_display_width(ch);
        if used + w > max_cols {
            break;
        }
        used += w;
        start = i;
    }
    (&s[start..], used)
}

/// Greedy flex-wrap of `items` under `max_w`, continuing wrapped rows with `prefix_cont`.
/// Every returned line fits within `max_w` printable cells.
pub fn flex_wrap_items(
    prefix_first: &str,
    prefix_cont: &str,
    sep: &str,
    items: &[String],
    max_w: usize,
) -> Vec<String> {
    let pf_w = visible_width(prefix_first);
    let pc_w = visible_width(prefix_cont);
    let sep_w = visible_width(sep);

    let mut lines: Vec<String> = Vec::new();
    let mut cur_line = String::from(prefix_first);
    let mut cur_w = pf_w;
    let mut first_in_line = true;

    for item in items {
        let item_w = visible_width(item);
        if !first_in_line && cur_w + sep_w + item_w > max_w {
            lines.push(format!("{}{}", cur_line, RESET));
            cur_line = String::from(prefix_cont);
            cur_w = pc_w;
            first_in_line = true;
        }
        if !first_in_line {
            cur_line.push_str(sep);
            cur_w += sep_w;
        }
        if cur_w + item_w > max_w {
            let avail = max_w.saturating_sub(cur_w).max(1);
            let (t_item, t_w) = truncate_ansi_to_width(item, avail);
            cur_line.push_str(&t_item);
            cur_w += t_w;
        } else {
            cur_line.push_str(item);
            cur_w += item_w;
        }
        first_in_line = false;
    }
    if !cur_line.is_empty() {
        lines.push(format!("{}{}", cur_line, RESET));
    }
    lines
}

/// Wraps the input buffer into display rows and reports where the cursor landed.
/// Returns `(rows, cursor_row, cursor_col_offset)`.
pub fn wrap_input_lines_with_cursor(
    chars: &[char],
    cursor_pos: usize,
    sel_range: Option<(usize, usize)>,
    max_line_cols: usize,
) -> (Vec<String>, usize, usize) {
    let cap = max_line_cols.max(8);
    let mut lines: Vec<String> = Vec::new();
    let mut cur_line = String::new();
    let mut cur_w = 0usize;
    let mut cursor_row = 0usize;
    let mut cursor_col_offset = 0usize;
    let mut cursor_recorded = false;
    let mut in_sel = false;

    for (i, &ch) in chars.iter().enumerate() {
        if i == cursor_pos {
            cursor_row = lines.len();
            cursor_col_offset = cur_w;
            cursor_recorded = true;
        }
        let want_sel = sel_range
            .map(|(s, e)| s < e && i >= s && i < e)
            .unwrap_or(false);
        if ch == '\n' {
            if in_sel {
                cur_line.push_str("\x1b[27m");
                in_sel = false;
            }
            lines.push(std::mem::take(&mut cur_line));
            cur_w = 0;
            continue;
        }
        let w = char_display_width(ch);
        if cur_w + w > cap && !cur_line.is_empty() {
            if in_sel {
                cur_line.push_str("\x1b[27m");
                in_sel = false;
            }
            lines.push(std::mem::take(&mut cur_line));
            cur_w = 0;
            if i == cursor_pos {
                cursor_row = lines.len();
                cursor_col_offset = 0;
            }
        }
        if want_sel != in_sel {
            cur_line.push_str(if want_sel { "\x1b[7m" } else { "\x1b[27m" });
            in_sel = want_sel;
        }
        if i == cursor_pos && !chars.is_empty() {
            if in_sel {
                cur_line.push_str("\x1b[27m");
            }
            cur_line.push_str("\x1b[46;30m");
            cur_line.push(ch);
            cur_line.push_str(RESET);
            if in_sel {
                cur_line.push_str("\x1b[7m");
            }
        } else {
            cur_line.push(ch);
        }
        cur_w += w;
    }

    if in_sel {
        cur_line.push_str("\x1b[27m");
    }
    if !cursor_recorded {
        cursor_row = lines.len();
        cursor_col_offset = cur_w;
        if !chars.is_empty() {
            cur_line.push_str(&format!("{}█{}", CYAN, RESET));
        }
    }
    lines.push(cur_line);
    if lines.is_empty() {
        lines.push(String::new());
    }
    (lines, cursor_row, cursor_col_offset)
}

/// Vertical bookkeeping for the bottom input dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DockGeometry {
    /// Rows to move up from the cursor row to land on the first dock row.
    pub up_to_start: usize,
    /// Rows between the cursor row and the last dock row.
    pub lines_below_cursor: usize,
    /// Value to carry into the next frame's `prev_top_w`.
    pub next_top_w: usize,
}

/// Computes the dock's vertical geometry.
///
/// Steady-state invariant: `up_to_start + lines_below_cursor == total_height - 1`, i.e. the
/// cursor row is always exactly between the rows above and below it. Breaking this invariant
/// is what used to push the prompt up into the scrollback.
pub fn compute_dock_geometry(
    prev_top_w: Option<usize>,
    top_count: usize,
    input_line_count: usize,
    bottom_count: usize,
    cursor_row: usize,
) -> DockGeometry {
    let lines_below_cursor = bottom_count + input_line_count.saturating_sub(1 + cursor_row);
    let next_top_w = top_count + cursor_row;
    // Steady state (Some): the previous frame's layout is known, so redraw relative to it.
    // Unanchored (None): layout is unknown (first frame, after a notice/resize, after model
    // output left the cursor mid-screen). Anchor to the bottom row instead: the dock's last
    // row lands exactly on the row the cursor already sits on, so the box never floats
    // mid-screen and never scrolls the terminal to reach its position.
    let total = top_count + input_line_count + bottom_count;
    let up_to_start = match prev_top_w {
        Some(prev) => prev.max(1),
        None => total.saturating_sub(1).max(1),
    };
    DockGeometry {
        up_to_start,
        lines_below_cursor,
        next_top_w,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_width_handles_ascii_wide_and_zero_width() {
        assert_eq!(char_display_width('a'), 1);
        assert_eq!(char_display_width('🟢'), 2);
        assert_eq!(char_display_width('\u{FE0F}'), 0);
        assert_eq!(char_display_width('\n'), 0);
    }

    #[test]
    fn truncate_keeps_escapes_and_counts_cells() {
        let (out, used) = truncate_ansi_to_width("\x1b[32mabcdef\x1b[0m", 3);
        assert_eq!(used, 3);
        assert!(out.starts_with("\x1b[32m"));
        assert!(out.contains("abc"));
        assert!(!out.contains('d'));
        assert!(out.ends_with(RESET));
    }

    #[test]
    fn truncate_ellipsis_marks_a_clipped_line() {
        let (out, used) = truncate_ansi_to_width_ellipsis("\x1b[32mabcdefghij\x1b[0m", 5);
        assert_eq!(used, 5);
        assert!(out.trim_end_matches(RESET).ends_with("abcd…"), "{out:?}");
        assert!(out.ends_with(RESET));
    }

    #[test]
    fn truncate_ellipsis_leaves_a_fitting_line_untouched() {
        let (out, used) = truncate_ansi_to_width_ellipsis("abc", 5);
        assert_eq!(used, 3);
        assert!(!out.contains('…'), "{out:?}");
    }

    #[test]
    fn truncate_middle_keeps_both_ends() {
        let long = "[local] cd ~/apps/spavn-cli && cargo test memory::";
        let (out, used) = truncate_ansi_to_width_middle(long, 30);
        assert_eq!(used, 30);
        assert!(out.starts_with("[local] cd"), "{out:?}");
        assert!(out.trim_end_matches(RESET).ends_with("memory::"), "{out:?}");
        assert!(out.ends_with(RESET));
    }

    #[test]
    fn truncate_middle_degrades_to_head_for_escaped_text() {
        let (out, used) = truncate_ansi_to_width_middle("\x1b[32mabcdefghij\x1b[0m", 5);
        assert_eq!(used, 5);
        assert!(out.trim_end_matches(RESET).ends_with("abcd…"), "{out:?}");
    }

    #[test]
    fn truncate_is_wide_char_aware() {
        let (_, used) = truncate_ansi_to_width("🟢🟢🟢", 4);
        assert_eq!(used, 4);
    }

    #[test]
    fn flex_wrap_never_exceeds_max_width() {
        let items: Vec<String> = ["alpha", "beta", "gamma", "delta", "epsilon"]
            .iter()
            .map(|s| format!("{}{}{}", DIM, s, RESET))
            .collect();
        for max_w in [12usize, 20, 33, 80] {
            for line in flex_wrap_items("head: ", "      ", " · ", &items, max_w) {
                assert!(
                    visible_width(&line) <= max_w,
                    "line `{line}` wider than {max_w}"
                );
            }
        }
    }

    #[test]
    fn flex_wrap_truncates_a_single_oversized_item() {
        let lines = flex_wrap_items("", "", " ", &["0123456789".to_string()], 4);
        assert_eq!(lines.len(), 1);
        assert_eq!(visible_width(&lines[0]), 4);
    }

    #[test]
    fn wrap_reports_cursor_at_end_of_wrapped_buffer() {
        let chars: Vec<char> = "abcdefghij".chars().collect();
        let (lines, cursor_row, cursor_col) = wrap_input_lines_with_cursor(&chars, 10, None, 4);
        assert_eq!(lines.len(), 2);
        assert_eq!(cursor_row, 1);
        assert_eq!(cursor_col, 2);
    }

    #[test]
    fn wrap_reports_cursor_row_for_mid_buffer_position() {
        let chars: Vec<char> = "abc".chars().collect();
        let (lines, cursor_row, cursor_col) = wrap_input_lines_with_cursor(&chars, 1, None, 8);
        assert_eq!(lines.len(), 1);
        assert_eq!(cursor_row, 0);
        assert_eq!(cursor_col, 1);
    }

    #[test]
    fn wrap_starts_a_new_row_on_explicit_newline() {
        let chars: Vec<char> = "ab\ncd".chars().collect();
        let (lines, cursor_row, _) = wrap_input_lines_with_cursor(&chars, 5, None, 40);
        assert_eq!(lines.len(), 2);
        assert_eq!(cursor_row, 1);
    }

    #[test]
    fn dock_geometry_round_trips_to_a_cursor_centred_block() {
        // (top_count, input_line_count, bottom_count, cursor_row). `top_count` is `max(1)` at
        // every call site, so `top + row >= 1` always holds — the `.max(1)` clamp below is then a
        // no-op and the steady-state invariant is exact.
        let cases = [
            (2usize, 1usize, 4usize, 0usize),
            (1, 3, 4, 2),
            (1, 1, 1, 0),
            (3, 5, 4, 4),
            (2, 1, 4, 0),
        ];
        for (top, input, bottom, row) in cases {
            assert!(top + row >= 1, "case must stay production-reachable");
            let first = compute_dock_geometry(None, top, input, bottom, row);
            let steady = compute_dock_geometry(Some(first.next_top_w), top, input, bottom, row);
            let total = top + input + bottom;
            assert_eq!(
                steady.up_to_start + steady.lines_below_cursor,
                total - 1,
                "geometry drifted for top={top} input={input} bottom={bottom} row={row}"
            );
            assert_eq!(steady.up_to_start, top + row);
        }
    }

    #[test]
    fn dock_geometry_first_frame_never_emits_zero_row_move() {
        // With no previous anchor the escape sequence must at least move one row (\x1b[1A).
        let first = compute_dock_geometry(None, 2, 1, 4, 0);
        assert!(first.up_to_start >= 1, "anchored up must never be zero");
    }

    #[test]
    fn dock_geometry_reserves_rows_below_the_last_input_row() {
        let g = compute_dock_geometry(Some(5), 2, 2, 3, 1);
        assert_eq!(g.lines_below_cursor, 3);
        assert_eq!(g.up_to_start, 5);
        assert_eq!(g.next_top_w, 3);
    }

    #[test]
    fn dock_geometry_unknown_anchor_pins_last_row_to_cursor() {
        // Unanchored (after `\x1b[999B` puts cursor on the bottom terminal row): moving up by
        // `total - 1` rows before printing `total` lines lands the dock's last row (`╰─`)
        // flush on the bottom terminal row without scrolling.
        let g = compute_dock_geometry(None, 2, 1, 1, 0);
        let total = 2 + 1 + 1;
        assert_eq!(g.up_to_start, total - 1);
        assert_eq!(g.lines_below_cursor, 1);
    }

    #[test]
    fn osc8_file_link_percent_encodes_spaces_and_extracts_line_ranges() {
        let linked = osc8_file_link("/tmp/my project/src/main.rs:42-80", None, "main.rs:42-80");
        assert!(linked.starts_with("\x1b]8;;file:///tmp/my%20project/src/main.rs#L42\x07"));
        assert!(linked.ends_with("\x1b]8;;\x07"));

        let norm = osc8_file_link("/tmp/a/../b/./file #1.rs:15:3", None, "file");
        assert!(norm.starts_with("\x1b]8;;file:///tmp/b/file%20%231.rs#L15\x07"));
    }

    #[test]
    fn osc8_link_rejects_unsafe_schemes_and_control_chars() {
        assert_eq!(osc8_link("javascript:alert(1)", "click"), "click");
        assert_eq!(osc8_link("https://example.com\x07bad", "click"), "click");
        let ok = osc8_link("https://spavn.dev/docs", "docs");
        assert_eq!(ok, "\x1b]8;;https://spavn.dev/docs\x07docs\x1b]8;;\x07");
    }

    #[test]
    fn truncate_closes_osc8_with_id_params() {
        let s = "\x1b]8;id=42;https://spavn.dev\x07hello world\x1b]8;;\x07";
        let (out, w) = truncate_ansi_to_width(s, 5);
        assert_eq!(w, 5);
        assert!(
            out.contains("\x1b]8;;\x07"),
            "open OSC 8 must be closed on truncation"
        );
    }

    #[test]
    fn trailing_ansi_state_tracks_open_osc8_and_sgr_across_wraps() {
        let mid = "\x1b]8;;https://spavn.dev/docs\x07\x1b[4;36mClick here";
        let (osc, sgr) = trailing_ansi_state(mid);
        assert_eq!(osc.as_deref(), Some("\x1b]8;;https://spavn.dev/docs\x07"));
        assert_eq!(sgr, "\x1b[4;36m");

        let closed = format!("{}\x1b[0m\x1b]8;;\x07 done", mid);
        let (osc2, sgr2) = trailing_ansi_state(&closed);
        assert_eq!(osc2, None);
        assert_eq!(sgr2, "");
    }

    #[test]
    fn kitty_graphics_apc_and_dcs_have_zero_width_and_survive_truncation() {
        let payload = "A".repeat(256);
        let kitty = format!(
            "\x1b7\x1b[11A  \x1b_Ga=T,f=100,c=54,r=12,C=1,q=2,m=1;{}\x1b\\\x1b_Gm=0;BBBB\x1b\\\x1b8",
            payload
        );
        assert_eq!(visible_width(&kitty), 2);
        let (out, used) = truncate_ansi_to_width(&kitty, 40);
        assert_eq!(used, 2);
        assert!(out.contains(&format!("m=1;{}\x1b\\", payload)));
        assert!(out.contains("\x1b_Gm=0;BBBB\x1b\\"));
        assert!(out.contains("\x1b8"));
    }
}
